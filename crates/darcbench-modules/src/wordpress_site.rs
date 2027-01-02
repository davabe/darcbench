//! `wordpress.site` - what a WordPress page costs on this machine.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `origin.cold` | ms | The first request after a deploy or a restart: nothing warm anywhere |
//! | `origin.warm` | ms | Steady-state page render - what almost every visitor actually gets |
//! | `database.archive` | ms | A category archive: many posts, many terms, many queries in one render |
//! | `admin.dashboard` | ms | Authenticated `wp-admin` - the page the site's owner waits on all day |
//! | `origin.capacity` | req/s | How many renders the machine sustains - the half a latency figure cannot answer |
//!
//! # This is the module the product exists for
//!
//! `docs/MARKET-RESEARCH.md` names WordPress hosting as the segment DARCBench
//! is aimed at, and every other module here measures a *component* of that:
//! `cpu.mixed` measures the silicon, `php.runtime` measures the interpreter,
//! `database.oltp` measures a database, `web.static` measures serving bytes.
//! This one measures the thing an operator is actually buying, which is none of
//! those and all of them at once.
//!
//! That is also why it is the only module that runs somebody else's
//! application. Everywhere else the rule is that DARCBench supplies the
//! workload, because a run against the operator's software measures their
//! configuration. Here the whole question is *"how will WordPress run on this
//! machine"*, and there is no way to answer it with a proxy for WordPress.
//!
//! # Cache disclosure, which is the point rather than a footnote
//!
//! `docs/BENCHMARK-METHODOLOGY.md` is blunt about it: *"WordPress performance
//! without a cache disclosure is meaningless."* A number from a site with a
//! page cache in front and a number from one without differ by two orders of
//! magnitude, and both are honest until somebody puts them in the same table.
//!
//! So this module installs **no page cache and no object cache**, and says so
//! in the bundle rather than leaving it to be inferred. Every figure here is
//! what WordPress costs when it actually renders. The `cold` and `warm` pair is
//! not a cached-versus-uncached comparison and is deliberately not named as
//! one: what differs between them is PHP's opcode cache and the database's
//! buffer pool, not a page cache, and `origin.warm` is a page WordPress built
//! from scratch every single time.
//!
//! Adding a page cache would need a plugin, which would need a download from
//! wordpress.org at run time - an unpinned dependency this codebase refuses
//! everywhere else, and one whose version would silently change the number.
//!
//! # The stack is two containers, which is new here
//!
//! Every module before this one measured a single container.
//! [`crate::container`] grew a private per-run network for this, and the
//! reasoning for that - and for why the network is not `--internal` - is
//! recorded on `Runtime::create_network`.
//!
//! WordPress is prevented from reaching the internet by `WP_HTTP_BLOCK_EXTERNAL`
//! instead, which is its own switch for refusing every outbound request it
//! would otherwise make. Without it a core or plugin update check against
//! api.wordpress.org can land inside a measured request.
//!
//! # Where the content comes from
//!
//! [`crate::wordpress_fixture`], which is checksum-pinned, and it is inserted
//! by WordPress's own `wp_insert_post` through `wp eval-file` - see
//! `Fixture::to_php_import` for why that rather than `wp import`, and for the
//! escaping.
//!
//! **A WordPress that returned a setup screen for every request would produce
//! fast, meaningless numbers**, which Phase 4's exit criterion names in as many
//! words. So the install is verified before anything is timed, and verified by
//! evidence rather than by an exit code: the homepage has to be a page, of
//! plausible size, containing a title the fixture generated.
//!
//! # What is not measured
//!
//! **A second PHP version, a second web server, and a second database.** This
//! stack is Apache and PHP 8.3 against MariaDB, pinned. Sweeping those would
//! multiply the runtime by the number of combinations to answer a question an
//! operator can answer by choosing their host's options - and a comparison
//! across two of them is not one these numbers support, which is why every one
//! is in `comparability`.

use std::io::Read;

use std::time::{Duration, Instant};

use crate::registry::MetricSpec;
use darcbench_protocol::metrics::{Metric, MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{outlier_indices, summarize, Summary};
use darcbench_protocol::ModuleId;

use crate::container::{disclosure, ContainerError, Ephemeral, Image, Launch, Runtime, Sandbox};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::wordpress_fixture::{Fixture, FixtureSize, FIXTURE_VERSION};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "2.0.1";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "wordpress.site";

const COLD: MetricSpec = MetricSpec::lower("origin.cold", "ms");
const WARM: MetricSpec = MetricSpec::lower("origin.warm", "ms");
const ARCHIVE: MetricSpec = MetricSpec::lower("database.archive", "ms");
const ADMIN: MetricSpec = MetricSpec::lower("admin.dashboard", "ms");
const CAPACITY: MetricSpec = MetricSpec::higher("origin.capacity", "req/s");

pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    vec![COLD, WARM, ARCHIVE, ADMIN, CAPACITY]
}

pub(crate) const DB_IMAGE_KEY: &str = "mariadb";
pub(crate) const WP_IMAGE_KEY: &str = "wordpress";
pub(crate) const CLI_IMAGE_KEY: &str = "wordpress-cli";

/// The runtime generates separate MariaDB root and application passwords.
/// The WordPress administrator has its own password for the shared loopback.
const DB_NAME: &str = "wordpress";
const DB_USER: &str = "wordpress";
const ADMIN_USER: &str = "darcbench";

/// Keep the password separate from the public run label and process arguments.
/// Hex is safe in the login form without a second escaping step.
fn admin_password() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex::encode(bytes))
}

fn install_command<'a>(url: &'a str, user: &'a str) -> [&'a str; 9] {
    [
        "wp",
        "core",
        "install",
        url,
        "--title=darcbench",
        user,
        "--prompt=admin_password",
        "--admin_email=darcbench@example.invalid",
        "--skip-email",
    ]
}

/// The corpus size this module measures against.
///
/// `Standard` - three hundred posts and a few hundred comments - rather than
/// `Small`. A thirty-post site fits entirely in any buffer pool and any
/// opcode cache, so it would measure a machine's cache hierarchy under a
/// workload nobody runs. It is fixed rather than chosen, because a corpus an
/// operator could select would make two runs incomparable while looking like
/// the same benchmark.
const CORPUS: FixtureSize = FixtureSize::Standard;

/// Timed requests per steady-state metric.
///
/// Nine, and the median is taken. A WordPress render is tens of milliseconds
/// on a good machine and hundreds on a bad one, which is the same order as a
/// garbage collection or a scheduler slice - so one sample is noise, and the
/// mean would follow whichever request collided with something.
const REQUESTS: usize = 9;

/// Untimed requests before each steady-state metric.
///
/// The opcode cache, the autoloaded options and the database's buffer pool all
/// warm on the first hit of a given path. `origin.cold` is where that cost is
/// measured deliberately; everywhere else it would be contamination.
///
/// Six rather than three, because three was not enough: with three, the first
/// steady-state metric measured after the cold start was still climbing out of
/// it. See the warm-up pass in `measure` for what that looked like.
const WARMUPS: usize = 6;

/// How long the whole stack gets to become a working site.
///
/// Generous: it covers MariaDB initialising a database, WordPress copying
/// itself into a volume, and the fixture being inserted post by post through
/// WordPress's API. On the machine this was written on that is about a minute;
/// on a small VPS with a slow disk it is several.
const SETUP_TIMEOUT: Duration = Duration::from_secs(900);

/// How long one HTTP request may take before it is abandoned.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Respect the resolved thread count, including a one-worker plan.
const MAX_CAPACITY_WORKERS: usize = 32;
/// How long the capacity phase saturates the machine.
///
/// Ten seconds. A WordPress render is tens of milliseconds, so this is
/// hundreds of requests - enough that the rate is a rate rather than a sample,
/// and short enough that the suite's heaviest module does not also become its
/// longest.
const CAPACITY_SECONDS: u64 = 10;

/// Smallest response that could be a rendered WordPress page.
///
/// WordPress's own setup screen and its error pages are a few kilobytes; a
/// rendered page with a theme, a menu and post content is tens. This is the
/// floor under "this is a page rather than a message about why there is not
/// one", and it is checked before anything is recorded.
const PLAUSIBLE_PAGE_BYTES: usize = 20 * 1024;

// ---------------------------------------------------------------------------
// Client and evidence
// ---------------------------------------------------------------------------

mod http;
#[cfg(test)]
use http::parse_response;
use http::Client;

#[derive(serde::Serialize)]
struct Attempt {
    warmup: bool,
    elapsed_ms: f64,
    status: Option<u16>,
    body_bytes: Option<usize>,
}

impl Attempt {
    fn usable(&self) -> bool {
        self.status == Some(200) && self.body_bytes.is_some_and(|n| n >= PLAUSIBLE_PAGE_BYTES)
    }
}

fn series(
    client: &Client<'_>,
    path: &str,
    cookies: &[String],
    warmup: bool,
) -> Result<Vec<Attempt>, ModuleError> {
    let count = if warmup { WARMUPS } else { REQUESTS };
    let mut attempts = Vec::with_capacity(count);
    for _ in 0..count {
        if client.reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let started = Instant::now();
        let response = client.get(path, cookies);
        if client.reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        attempts.push(Attempt {
            warmup,
            elapsed_ms: response.as_ref().map_or_else(
                || started.elapsed().as_secs_f64() * 1_000.0,
                |r| r.elapsed_ms,
            ),
            status: response.as_ref().map(|r| r.status),
            body_bytes: response.map(|r| r.body_bytes),
        });
    }
    Ok(attempts)
}

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

pub struct WordpressSite {
    manifest: ModuleManifest,
}

impl Default for WordpressSite {
    fn default() -> Self {
        Self::new()
    }
}

impl WordpressSite {
    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // conformance to the `ModuleId` grammar is asserted by a unit test in
        // this file, so this cannot fail in a built binary.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.into(),
                title: "WordPress site".into(),
                purpose: "Measure what a WordPress page costs on this machine - cold, warm, an \
                          archive and the admin dashboard - against a WordPress and MariaDB this \
                          agent creates in containers and destroys when the module ends."
                    .into(),
                repetition_policy: RepetitionPolicy::Fixed,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec![
                    crate::container::LIMITS_REQUIREMENT.into(),
                    "Docker on /var/run/docker.sock (Engine 28+ for published ports) or local Podman, with MariaDB, WordPress and WP-CLI preloaded by digest".into(),
                    "3 GiB of free memory for MariaDB, WordPress and one simultaneous WP-CLI container"
                        .into(),
                    "350 MiB in the local container store for the WordPress volume plus a 2 GiB reserve"
                        .into(),
                ],
                // WordPress is the one entry in the image allow-list that is
                // not on a tmpfs: WP-CLI has to see the same files Apache is
                // serving, and a tmpfs is visible to exactly one container. So
                // this writes to the daemon's storage, like
                // `deployment.container` and for a different reason.
                max_bytes_written: crate::container::space::WORDPRESS.total(),
                max_network_bytes: 0,
                cleanup: "The module removes its containers, anonymous volume and network, including on failure. After a crash or daemon outage, check the per-run label com.getdarc.darcbench.run and confirm the run has stopped before removing leftovers.".into(),
                validation: vec![
                    "The install is verified before anything is timed, by evidence rather than by \
                     an exit code: the homepage must be a page of plausible size containing a \
                     title the fixture generated. A WordPress serving a setup screen would \
                     produce fast, meaningless numbers."
                        .into(),
                    "The import must insert exactly the number of posts and comments the fixture \
                     contains, and report the fixture's own checksum back. A partial import is a \
                     different site."
                        .into(),
                    "The admin measurement must be authenticated. An unauthenticated wp-admin \
                     request is a redirect with an empty body, which would be the fastest page on \
                     the site and a measurement of nothing."
                        .into(),
                    "Every sequential request records its elapsed time and HTTP outcome. Capacity counts successes, failures and unfinished requests separately.".into(),
                    "A timed series needs a strict majority of complete HTTP 200 responses with at least 20 KiB of body data.".into(),
                    "Any metric whose coefficient of variation exceeds the stability bound \
                     raises a warning and degrades the result."
                        .into(),
                ],
                limitations: vec![
                    "The MariaDB and WordPress counters cover separate, overlapping service windows. They include setup and readiness and exclude WP-CLI processes.".into(),
                    "WordPress blocks external HTTP through WP_HTTP_BLOCK_EXTERNAL. Its private bridge supports host port publishing and does not enforce an outbound firewall.".into(),
                    "NO page cache and NO object cache are installed, and every figure here is \
                     what WordPress costs when it actually renders. docs/BENCHMARK-METHODOLOGY.md \
                     requires that disclosure because a cached and an uncached number differ by \
                     two orders of magnitude and both are honest until somebody puts them in one \
                     table."
                        .into(),
                    "`origin.cold` and `origin.warm` are NOT a cached-versus-uncached pair. What \
                     differs between them is PHP's opcode cache and the database's buffer pool; \
                     both are pages WordPress built from scratch."
                        .into(),
                    "One stack only: Apache with PHP 8.3 against MariaDB, all pinned by digest. A \
                     comparison across a different PHP version, web server or database is not one \
                     these numbers support, which is why each is declared in comparability."
                        .into(),
                    "The theme is whichever one the pinned WordPress ships as its default. A \
                     theme is a large part of what a render costs, so this measures WordPress's \
                     own theme rather than the operator's - the same choice web.static makes \
                     about serving its own origin rather than the operator's nginx."
                        .into(),
                    "The client shares CPU with both services. Latency requests run sequentially before the concurrent capacity phase.".into(),
                    "WordPress is served over plaintext HTTP on loopback. TLS termination is a \
                     real cost of running a site and is measured by web.static, which does it \
                     without a CMS in the way."
                        .into(),
                    "Capacity uses 1–32 workers for a fixed ten-second window. Requests still in flight at the deadline reduce the success fraction and never contribute to throughput.".into(),
                ],
                comparability: vec![
                    "wordpress_image".into(),
                    "wordpress_version".into(),
                    "php_version".into(),
                    "mariadb_image".into(),
                    "mariadb_version".into(),
                    "fixture_version".into(),
                    "fixture_checksum".into(),
                    "object_cache".into(),
                    "page_cache".into(),
                    "opcache".into(),
                    "theme".into(),
                    "sandbox".into(),
                    "capacity.workers".into(),
                ],
                stability_cv_bound: 0.2,
            },
        }
    }
}

impl BenchmarkModule for WordpressSite {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    /// Every request, both containers and the fixture insert happen where this
    /// process's CPU accounting cannot see them.
    fn workload_runs_outside_this_process(&self) -> bool {
        true
    }

    /// WP-CLI runs alongside MariaDB and WordPress during setup and disclosure.
    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        crate::container::sandbox_memory_budget_bytes() * 3
    }

    /// Dominated by setup rather than by measurement.
    ///
    /// The full latency schedule sends 58 requests plus authentication.
    /// Setup imports three hundred posts through the WordPress API.
    /// Slow hosts can exceed this planning estimate.
    fn estimated_duration_s(&self, _params: &ModuleParams) -> u64 {
        360
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let images = StackImages::resolve()?;
        let runtime =
            Runtime::for_run(reporter, params.scratch_dir.as_deref()).map_err(not_measured)?;
        runtime.require_loopback().map_err(not_measured)?;
        images.ensure_present(&runtime)?;
        runtime.check_storage(crate::container::space::WORDPRESS, None)?;
        runtime.probe_limits(images.database)?;
        let run_id = runtime.id();
        let network = runtime.create_network().map_err(not_measured)?;
        let workers = params.effective_threads().clamp(1, MAX_CAPACITY_WORKERS);
        let outcome = self.with_stack(&runtime, &images, run_id, &network, reporter, workers);
        runtime.remove_network(&network);
        runtime.finish(outcome)
    }
}

/// The three allow-list entries this module runs, resolved together.
///
/// Together rather than one at a time, because a stack missing one of them is
/// not a partial measurement - it is no measurement, and an operator should
/// hear that before a container starts rather than after two of them have.
struct StackImages {
    database: &'static Image,
    web: &'static Image,
    cli: &'static Image,
}

impl StackImages {
    fn resolve() -> Result<Self, ModuleError> {
        let get = |key: &str| -> Result<&'static Image, ModuleError> {
            let image = Image::from_allow_list(key).ok_or_else(|| {
                ModuleError::Precondition(format!(
                    "`{key}` is not on the container image allow-list, so this module has \
                     nothing it is permitted to run."
                ))
            })?;
            image.reference().map_err(not_measured)?;
            Ok(image)
        };
        Ok(Self {
            database: get(DB_IMAGE_KEY)?,
            web: get(WP_IMAGE_KEY)?,
            cli: get(CLI_IMAGE_KEY)?,
        })
    }

    fn ensure_present(&self, runtime: &Runtime<'_>) -> Result<(), ModuleError> {
        for image in [self.database, self.web, self.cli] {
            runtime.ensure_image_present(image).map_err(not_measured)?;
        }
        Ok(())
    }
}

impl WordpressSite {
    /// Everything that happens while both containers exist.
    ///
    /// Split out so their lifetimes are one scope: whatever happens in here,
    /// both sandboxes drop on the way out and `Drop` removes them.
    #[allow(clippy::too_many_arguments)]
    fn with_stack(
        &self,
        runtime: &Runtime<'_>,
        images: &StackImages,
        run_id: &str,
        network: &str,
        reporter: &dyn ModuleReporter,
        workers: usize,
    ) -> Result<ModuleOutput, ModuleError> {
        let db_env = vec![
            "MARIADB_ROOT_HOST=localhost".into(),
            format!("MARIADB_DATABASE={DB_NAME}"),
            format!("MARIADB_USER={DB_USER}"),
        ];
        let database = Sandbox::launch_with(
            runtime,
            images.database,
            run_id,
            &Launch {
                env: &db_env,
                network: Some(network),
                ..Launch::default()
            },
        )
        .map_err(setup_error("database startup"))?;

        // The web container addresses the database by the network alias the
        // tier gives it, which is the image key.
        let wp_env = vec![
            format!("WORDPRESS_DB_HOST={}", images.database.key()),
            format!("WORDPRESS_DB_USER={DB_USER}"),
            format!("WORDPRESS_DB_NAME={DB_NAME}"),
            // WordPress's own refusal to make outbound HTTP requests. Without
            // it a core or plugin update check can land inside a measured
            // request. See `Runtime::create_network` for why this rather than
            // an internal network.
            "WORDPRESS_CONFIG_EXTRA=define('WP_HTTP_BLOCK_EXTERNAL', true);".to_string(),
        ];
        // Waited on, unlike the first version of this: WP-CLI arriving while
        // the image's entrypoint is still writing `wp-config.php` fails with
        // `Strange wp-config.php file`, which is a true statement about a file
        // that was about to be finished.
        // Database bootstrap can take minutes. Refresh the volume budget
        // immediately before the web image populates its shared directory.
        runtime.check_storage(crate::container::space::WORDPRESS, None)?;
        let web = Sandbox::launch_with(
            runtime,
            images.web,
            run_id,
            &Launch {
                env: &wp_env,
                network: Some(network),
                ..Launch::default()
            },
        )
        .map_err(setup_error("web startup"))?;

        let address = web
            .address()
            .ok_or_else(|| ModuleError::Precondition("no WordPress loopback address".into()))?;
        let base = format!("http://127.0.0.1:{}", address.port());

        let admin_password = self.install(runtime, images, web.id(), network, &wp_env, &base)?;
        let imported = self.import(runtime, images, web.id(), network, &wp_env)?;

        // The cold request has to be the *first* request, so it is taken here
        // rather than after a verification pass that would have warmed
        // everything it was measuring. Its body is what the verification then
        // reads: one request, both jobs, and no way for the two to disagree
        // about which page was looked at.
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let client = Client { address, reporter };
        let cold = self.cold_request(&client, &imported)?;

        let mut output = self.measure(
            runtime,
            images,
            run_id,
            network,
            &wp_env,
            &web,
            cold,
            imported,
            &admin_password,
            &client,
            workers,
        )?;
        web.record_resources(WP_IMAGE_KEY, &mut output)?;
        database.record_resources(DB_IMAGE_KEY, &mut output)?;
        Ok(output)
    }

    /// The first request the site ever serves, timed, and checked.
    fn cold_request(
        &self,
        client: &Client<'_>,
        imported: &Imported,
    ) -> Result<Attempt, ModuleError> {
        let response = client.get("/", &[]);
        if client.reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let page = response.ok_or_else(|| {
            ModuleError::Precondition("the site did not return a complete homepage".into())
        })?;
        if !page.usable() {
            return Err(ModuleError::Precondition(format!(
                "homepage returned HTTP {} with {} body bytes",
                page.status, page.body_bytes
            )));
        }
        self.verify(&String::from_utf8_lossy(page.body()), imported)?;
        Ok(Attempt {
            warmup: false,
            elapsed_ms: page.elapsed_ms,
            status: Some(page.status),
            body_bytes: Some(page.body_bytes),
        })
    }
    /// Runs `wp core install`, then confirms WordPress agrees that it worked.
    fn install(
        &self,
        runtime: &Runtime<'_>,
        images: &StackImages,
        web_id: &str,
        network: &str,
        env: &[String],
        base: &str,
    ) -> Result<String, ModuleError> {
        let password = admin_password().map_err(|error| {
            ModuleError::Precondition(format!(
                "cannot generate a temporary WordPress password ({error})"
            ))
        })?;
        let input = format!("{password}\n");
        let options = Ephemeral {
            env,
            network: Some(network),
            volumes_from: Some(web_id),
            stdin: Some(input.as_bytes()),
        };
        // `wp` explicitly rather than relying on the image's entrypoint to add
        // it. It does not always: the same invocation without it came back
        // `exec: core: not found`.
        let installed = runtime
            .run_ephemeral_with(
                images.cli,
                &format!("{}-install", runtime.id()),
                &install_command(
                    &format!("--url={base}"),
                    &format!("--admin_user={ADMIN_USER}"),
                ),
                &options,
                SETUP_TIMEOUT,
            )
            .map_err(setup_error("WP-CLI installation"))?;
        if !installed.succeeded() {
            // A prompt can echo input. Never put its output in a bundle.
            return Err(ModuleError::Precondition(
                "WP-CLI could not install WordPress".into(),
            ));
        }
        Ok(password)
    }

    /// Inserts the fixture and returns what WordPress says it inserted.
    fn import(
        &self,
        runtime: &Runtime<'_>,
        images: &StackImages,
        web_id: &str,
        network: &str,
        env: &[String],
    ) -> Result<Imported, ModuleError> {
        let fixture = Fixture::generate(CORPUS);
        let script = fixture.to_php_import();

        // `-` is WP-CLI's "read the script from standard input", which is what
        // lets a 1.6 MB fixture reach the container without a host path
        // appearing in an argument vector.
        let output = runtime
            .run_ephemeral_with(
                images.cli,
                &format!("{}-import", runtime.id()),
                &["wp", "eval-file", "-"],
                &Ephemeral {
                    env,
                    network: Some(network),
                    volumes_from: Some(web_id),
                    stdin: Some(script.as_bytes()),
                },
                SETUP_TIMEOUT,
            )
            .map_err(setup_error("WP-CLI import"))?;

        if !output.succeeded() {
            return Err(ModuleError::Precondition(
                "WP-CLI exited unsuccessfully during fixture import".into(),
            ));
        }
        let reported = parse_import(&output.stdout).ok_or_else(|| {
            ModuleError::Precondition(
                "WP-CLI did not return a unique valid fixture receipt. Import could not be verified.".into(),
            )
        })?;

        let expected_posts = fixture.posts.len();
        let expected_comments: usize = fixture.posts.iter().map(|p| p.comments.len()).sum();
        if reported.posts != expected_posts
            || reported.comments != expected_comments
            || reported.checksum != fixture.checksum()
        {
            // A partial import is a different site, and its numbers would be a
            // measurement of that site rather than of this machine.
            return Err(ModuleError::Precondition(
                "WP-CLI reported a different post count, comment count or checksum. The site was not measured.".into(),
            ));
        }
        Ok(reported)
    }

    /// Confirms the site is a site, by looking at one.
    ///
    /// Phase 4's exit criterion in as many words: *verify the installation
    /// before recording anything*. An exit code from `wp core install` is not
    /// that - it says the command believed it succeeded - so this asks the
    /// server the same question a visitor would.
    fn verify(&self, body: &str, imported: &Imported) -> Result<(), ModuleError> {
        // The strongest of the three: the content this module inserted has to
        // be on the page it is about to time. A themed WordPress with an empty
        // database passes the two checks above.
        let fixture = Fixture::generate(CORPUS);
        let title = fixture
            .posts
            .iter()
            .find(|post| post.kind == "post")
            .map(|post| post.title.clone())
            .unwrap_or_default();
        if !title.is_empty() && !body.contains(title.as_str()) {
            return Err(ModuleError::Precondition(format!(
                "the homepage did not contain `{title}`, which the import said it had inserted \
                 ({} posts, checksum {}). The site is serving something other than the fixture.",
                imported.posts, imported.checksum
            )));
        }
        Ok(())
    }
}

impl WordpressSite {
    /// Four latency metrics followed by a fixed-window capacity phase.
    #[allow(clippy::too_many_arguments)]
    fn measure(
        &self,
        runtime: &Runtime<'_>,
        images: &StackImages,
        run_id: &str,
        network: &str,
        env: &[String],
        web: &Sandbox<'_>,
        cold: Attempt,
        imported: Imported,
        admin_password: &str,
        client: &Client<'_>,
        workers: usize,
    ) -> Result<ModuleOutput, ModuleError> {
        let reporter = client.reporter;
        let cold_ms = cold.elapsed_ms;
        let mut attempts = serde_json::Map::new();
        attempts.insert(COLD.key.into(), serde_json::json!([cold]));
        let mut metrics = Vec::new();
        let mut warnings = Vec::new();

        // One observation by definition: a site is only cold once, and running
        // it again would need the whole stack rebuilt. Published with no
        // distribution rather than with a fabricated one.
        metrics.push(Metric {
            key: COLD.key.into(),
            label: "Homepage, cold".into(),
            unit: COLD.unit.into(),
            value: cold_ms,
            direction: COLD.direction,
            summary: single(cold_ms),
            samples: Vec::new(),
            outliers: Vec::new(),
            measures_dispersion: false,
            tail_quantile: false,
        });

        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }

        // The archive path is query-string rather than pretty, because the
        // permalink structure a fresh WordPress installs with is the plain one
        // and rewriting it would measure a different set of queries than the
        // site actually ships with.
        let category = Fixture::generate(CORPUS)
            .categories
            .first()
            .map(|term| term.slug.clone())
            .unwrap_or_default();
        let archive = format!("/?category_name={category}");

        // Warm both public paths before timing either. Authentication is
        // performed later, so the dashboard has one local warm-up pass.
        let home = series(client, "/", &[], true)?;
        let archive_warm = series(client, &archive, &[], true)?;
        let mut record = |spec: MetricSpec,
                          label: &str,
                          path: &str,
                          cookies: &[String],
                          mut rows: Vec<Attempt>|
         -> Result<(), ModuleError> {
            rows.extend(series(client, path, cookies, true)?);
            rows.extend(series(client, path, cookies, false)?);
            let samples = rows
                .iter()
                .filter(|a| !a.warmup && a.usable())
                .map(|a| a.elapsed_ms)
                .collect();
            if rows.iter().any(|a| a.warmup && !a.usable()) {
                warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    metric_key: Some(spec.key.into()),
                    message: format!("A warm-up for {} returned no usable page.", spec.key),
                });
            }
            attempts.insert(spec.key.into(), serde_json::json!(rows));
            push_distribution(&mut metrics, &mut warnings, spec, label, samples);
            Ok(())
        };
        record(WARM, "Homepage, warm", "/", &[], home)?;
        record(ARCHIVE, "Category archive", &archive, &[], archive_warm)?;
        match self.log_in(client, admin_password) {
            Some(session) => record(ADMIN, "Admin dashboard", "/wp-admin/", &session, Vec::new())?,
            None => {
                warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    metric_key: Some(ADMIN.key.into()),
                    message:
                        "Could not verify a signed-in admin session. Dashboard timing withheld."
                            .into(),
                });
                attempts.insert(ADMIN.key.into(), serde_json::json!([]));
            }
        }
        // --- capacity ---------------------------------------------------------
        //
        // **Last, and that placement is the measurement's own precondition.**
        // This phase drives the machine to saturation; anything timed after it
        // would be timed against a machine still working through the queue it
        // left. The three latency metrics above are all taken first, on a
        // quiet stack, which is what makes them latency figures rather than
        // latency-under-some-load figures nobody declared.
        //
        // Closed-loop on purpose, and it is not a contradiction of everything
        // this codebase says about coordinated omission: workers looping flat
        // out ask the machine for everything it will give and report what it
        // gave. That is exactly the capacity question, and the phase produces
        // no latency distribution for the omission to distort. See
        // `loadgen::fixed_capacity`.
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let sample = crate::loadgen::fixed_capacity(
            workers,
            Duration::from_secs(CAPACITY_SECONDS),
            || reporter.is_cancelled(),
            |end| client.capacity_request(end),
        )?;
        let capacity = sample.completed as f64 / CAPACITY_SECONDS as f64;
        if sample.errors > 0 {
            warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: format!("{} requests failed during the WordPress capacity phase, with {} successful responses.", sample.errors, sample.completed),
                metric_key: Some(CAPACITY.key.into()),
            });
        }
        if sample.completed > sample.errors + sample.unfinished {
            metrics.push(Metric {
                key: CAPACITY.key.into(),
                label: "Homepage renders sustained".into(),
                unit: CAPACITY.unit.into(),
                value: capacity,
                direction: CAPACITY.direction,
                summary: single(capacity),
                samples: Vec::new(),
                outliers: Vec::new(),
                measures_dispersion: false,
                tail_quantile: false,
            });
        } else {
            warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message:
                    "the capacity phase lacked a majority of successful requests, so no rate is \
                          reported. A rate of zero would read as a machine that cannot serve \
                          WordPress at all, which is a claim this phase is not entitled to make \
                          on its own."
                        .into(),
                metric_key: Some(CAPACITY.key.into()),
            });
        }

        // The variance sweep, over the metric list rather than inside one
        // construction path - the shape `network.transfer` arrived at after
        // making the same promise true for some of its metrics and false for
        // the rest.
        for metric in &metrics {
            let Some(cv) = metric.summary.cv else {
                continue;
            };
            if metric.summary.is_unstable(self.manifest.stability_cv_bound) {
                warnings.push(Warning {
                    code: WarningCode::HighVariance,
                    message: format!(
                        "`{}` varied by {:.0}% across requests (bound {:.0}%). A WordPress render \
                         touches PHP, the database and the filesystem in one request, so this is \
                         usually the machine being shared rather than any one of the three being \
                         inconsistent.",
                        metric.key,
                        cv * 100.0,
                        self.manifest.stability_cv_bound * 100.0
                    ),
                    metric_key: Some(metric.key.clone()),
                });
            }
        }

        let mut context = self.disclosure(
            runtime, images, run_id, network, env, web, imported, workers,
        );
        context.insert("page_attempts".into(), attempts.into());
        context.insert(
            "capacity".into(),
            serde_json::json!({
                "workers": workers, "seconds": CAPACITY_SECONDS,
                "elapsed_us": sample.elapsed.as_micros() as u64,
                "completed": sample.completed, "errors": sample.errors,
                "unfinished": sample.unfinished,
            }),
        );
        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }

    /// Signs in and returns the session cookies, or `None`.
    ///
    /// The same exchange a browser makes: a form POST to `wp-login.php`
    /// carrying the test cookie WordPress insists on, and the `Set-Cookie`
    /// headers it answers with.
    ///
    /// `None` rather than an error, because a failure here costs one metric
    /// and not the run - and because the caller says so in a warning instead
    /// of measuring a signed-out redirect.
    fn log_in(&self, client: &Client<'_>, admin_password: &str) -> Option<Vec<String>> {
        // WordPress refuses a login unless the client demonstrates it keeps
        // cookies, by sending back one the login form set. Sending it up front
        // is what a browser does on its second attempt.
        let test_cookie = "wordpress_test_cookie=WP%20Cookie%20check".to_string();
        let body = format!(
            "log={ADMIN_USER}&pwd={admin_password}&wp-submit=Log+In&testcookie=1&redirect_to=%2Fwp-admin%2F"
        );
        let response = client.request(
            "/wp-login.php",
            std::slice::from_ref(&test_cookie),
            Some(&body),
            None,
        )?;
        // A successful login is a redirect that sets cookies. A *failed* one
        // is a 200 with the form again - which is why the status is checked
        // rather than only the cookies.
        if response.status != 302 {
            return None;
        }
        let session: Vec<String> = response
            .cookies
            .into_iter()
            .filter(|cookie| cookie.starts_with("wordpress_") || cookie.starts_with("wp-settings"))
            // A logged-out response also sets `wordpress_test_cookie`, and a
            // session made only of that is not a session.
            .filter(|cookie| !cookie.starts_with("wordpress_test_cookie"))
            .collect();
        if session.is_empty() {
            return None;
        }

        // Proven rather than assumed: wp-admin must answer 200 with a page,
        // where a signed-out request gets a 302 and no body.
        if client.reporter.is_cancelled() {
            return None;
        }
        client
            .get("/wp-admin/", &session)?
            .usable()
            .then_some(session)
    }
    /// Everything the bundle must record about what was measured.
    #[allow(clippy::too_many_arguments)]
    fn disclosure(
        &self,
        runtime: &Runtime<'_>,
        images: &StackImages,
        run_id: &str,
        network: &str,
        env: &[String],
        web: &Sandbox<'_>,
        imported: Imported,
        workers: usize,
    ) -> serde_json::Map<String, serde_json::Value> {
        // **Asked of the container that served the requests, not of WP-CLI.**
        // The first version of this asked WP-CLI for both, and both answers
        // were wrong in a way that mattered: WP-CLI is a *different image*, so
        // `php_version` came back 8.3.33 where Apache was running 8.3.31, and
        // `opcache` came back `disabled` because `opcache.enable_cli` is 0
        // while `opcache.enable` - the one that governs every measured request
        // - is 1.
        //
        // Both are comparability keys. A comparison layer refusing or allowing
        // a comparison on a false fact is worse than one with no fact at all.
        type Parser = fn(&crate::runtime_exec::Output) -> Option<&str>;
        let ask_web = |parse: Parser, argv: &[&str]| -> String {
            web.exec(argv, SETUP_TIMEOUT)
                .ok()
                .and_then(|output| parse(&output).map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_string())
        };

        let ask = |parse: Parser, argv: &[&str]| -> String {
            runtime
                .run_ephemeral_with(
                    images.cli,
                    &format!("{run_id}-ask"),
                    argv,
                    &Ephemeral {
                        env,
                        network: Some(network),
                        volumes_from: Some(web.id()),
                        stdin: None,
                    },
                    SETUP_TIMEOUT,
                )
                .ok()
                .and_then(|output| parse(&output).map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_string())
        };

        let mut context = serde_json::Map::new();
        for (key, value) in [
            (
                "wordpress_image",
                images.web.reference().unwrap_or("unknown").to_string(),
            ),
            (
                "mariadb_image",
                images.database.reference().unwrap_or("unknown").to_string(),
            ),
            (
                "wordpress_version",
                ask(disclosure::version, &["wp", "core", "version"]),
            ),
            (
                "php_version",
                ask_web(disclosure::version, &["php", "-r", "echo PHP_VERSION;"]),
            ),
            (
                "mariadb_version",
                ask(
                    disclosure::version,
                    &[
                        "wp",
                        "db",
                        "query",
                        "SELECT VERSION();",
                        "--skip-column-names",
                    ],
                ),
            ),
            (
                "theme",
                ask(
                    disclosure::theme,
                    &["wp", "theme", "list", "--status=active", "--field=name"],
                ),
            ),
            (
                "opcache",
                // The directive rather than `opcache_get_status()`. The status
                // call reports the SAPI it is asked in, and asking from a
                // command line says nothing about Apache - `opcache.enable_cli`
                // is 0 in this image while `opcache.enable` is 1.
                match ask_web(
                    disclosure::opcache,
                    &["php", "-r", "echo ini_get('opcache.enable') ?: '0';"],
                )
                .as_str()
                {
                    "1" | "On" | "on" => "enabled for the web SAPI (opcache.enable=1), which is \
                                          the one that served every measured request"
                        .to_string(),
                    other => format!("opcache.enable={other} for the web SAPI"),
                },
            ),
            ("fixture_version", FIXTURE_VERSION.to_string()),
            ("fixture_checksum", imported.checksum.clone()),
            ("fixture_size", CORPUS.as_str().to_string()),
            (
                "object_cache",
                "none. No persistent object cache is installed, so every request rebuilds what a \
                 Redis or Memcached drop-in would have kept. docs/BENCHMARK-METHODOLOGY.md \
                 requires this disclosure: a cached and an uncached WordPress differ by two \
                 orders of magnitude."
                    .to_string(),
            ),
            (
                "page_cache",
                "none. Every measured request was rendered by PHP. Installing one would need a \
                 plugin downloaded from wordpress.org at run time, which is an unpinned \
                 dependency this project refuses everywhere else."
                    .to_string(),
            ),
            (
                "cold_versus_warm",
                "origin.cold is the first request the site ever served and origin.warm is its \
                 steady state. The difference is PHP's opcode cache and the database's buffer \
                 pool warming - NOT a page cache. Both are pages WordPress built from scratch."
                    .to_string(),
            ),
            (
                "outbound_http",
                "blocked. WP_HTTP_BLOCK_EXTERNAL is defined, so WordPress makes no request to \
                 api.wordpress.org or anywhere else during a measurement."
                    .to_string(),
            ),
            (
                "capacity_workers",
                format!(
                    "{workers} closed-loop workers for {CAPACITY_SECONDS}s, run last so the \
                     saturation cannot reach the latency metrics above it"
                ),
            ),
            (
                "client_shares_the_machine",
                "yes. The client uses sequential latency requests and concurrent capacity workers."
                    .to_string(),
            ),
            (
                "wordpress_files",
                "a container volume in the daemon's storage, on a host filesystem. Unlike every \
                 other sandbox here this is not a tmpfs, because WP-CLI has to see the same files \
                 Apache is serving and a tmpfs is visible to one container."
                    .to_string(),
            ),
        ] {
            context.insert(key.to_string(), serde_json::Value::String(value));
        }
        context.insert(
            "fixture_posts_imported".to_string(),
            serde_json::Value::from(imported.posts as u64),
        );
        context.insert(
            "fixture_comments_imported".to_string(),
            serde_json::Value::from(imported.comments as u64),
        );
        context.insert(
            "images_fetched_during_this_run".to_string(),
            serde_json::Value::Bool(false),
        );
        context
    }
}

/// Publishes a metric from repeated requests, or says why it did not.
fn push_distribution(
    metrics: &mut Vec<Metric>,
    warnings: &mut Vec<Warning>,
    spec: MetricSpec,
    label: &str,
    samples: Vec<f64>,
) {
    let key = spec.key;
    let needed = REQUESTS.div_ceil(2);
    let Some(summary) = summarize(&samples).filter(|_| samples.len() >= needed) else {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!(
                "`{key}` got {} usable response(s) from {REQUESTS} requests, which is not enough \
                 to report. A response that was not a 200 of plausible size contributes nothing: \
                 an error page and a redirect are the two fastest things a WordPress can return, \
                 so admitting either would reward the site for breaking.",
                samples.len()
            ),
            metric_key: Some(key.to_string()),
        });
        return;
    };
    if samples.len() < REQUESTS {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!("Only {} of {REQUESTS} requests for `{key}` produced usable responses. The distribution includes those responses.", samples.len()),
            metric_key: Some(key.into()),
        });
    }
    metrics.push(Metric {
        key: key.into(),
        label: label.into(),
        unit: spec.unit.into(),
        // The median rather than the mean, because a request that collided
        // with something else on the machine is a long tail and the mean
        // follows it.
        value: summary.median,
        direction: spec.direction,
        outliers: outlier_indices(&samples, 3.5),
        summary,
        samples: samples
            .iter()
            .enumerate()
            .map(|(rep, value)| MetricSample {
                rep: rep as u32,
                value: *value,
                duration_ms: *value,
                warmup: false,
            })
            .collect(),
        measures_dispersion: false,
        tail_quantile: false,
    });
}

/// A [`Summary`] for a figure with exactly one observation.
///
/// `cv` is `None` rather than zero: zero claims the measurement was perfectly
/// stable, `None` says it was measured once. A site is only cold once.
fn single(value: f64) -> Summary {
    Summary {
        n: 1,
        min: value,
        max: value,
        mean: value,
        median: value,
        stddev: 0.0,
        cv: None,
        // A single observation has no interval, and inventing one would be a
        // claim about a distribution nobody sampled.
        // One observation has no distribution, so it has no spread of any
        // kind - the same reason `cv` is `None` rather than zero.
        mad: None,
        ci95: None,
    }
}

/// What the import script reported back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Imported {
    pub(crate) posts: usize,
    pub(crate) comments: usize,
    pub(crate) checksum: String,
}

/// Reads the fixed last line the import script prints.
///
/// A fixed shape rather than prose precisely so this can be parsed: the module
/// has to compare what WordPress says it inserted against what the fixture
/// contains, and "it seemed to work" is not a comparison.
pub(crate) fn parse_import(output: &str) -> Option<Imported> {
    // PHP may print a notice before the receipt. Only the final nonempty
    // line can be a receipt, and a second marker makes it ambiguous.
    let mut lines = output.lines().rev().filter(|line| !line.is_empty());
    let receipt = lines.next()?.strip_prefix("DARCBENCH_IMPORT posts=")?;
    if lines.any(|line| line.contains("DARCBENCH_IMPORT")) {
        return None;
    }
    let (posts, receipt) = receipt.split_once(" comments=")?;
    let (comments, checksum) = receipt.split_once(" checksum=")?;
    if checksum.len() != 64
        || !checksum
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let count = |field: &str| {
        let value = field.parse::<usize>().ok()?;
        (field == value.to_string()).then_some(value)
    };
    Some(Imported {
        posts: count(posts)?,
        comments: count(comments)?,
        checksum: checksum.to_owned(),
    })
}

/// The stack has several services. Keep the public step next to a
/// precondition failure without reclassifying cancellation or cleanup.
fn setup_error(step: &'static str) -> impl FnOnce(ContainerError) -> ModuleError {
    move |error| match ModuleError::from(error) {
        ModuleError::Precondition(detail) => {
            ModuleError::Precondition(format!("During WordPress {step}, {detail}"))
        }
        other => other,
    }
}

fn not_measured(error: ContainerError) -> ModuleError {
    error.into()
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn service_steps_distinguish_failures_and_preserve_cancellation_and_cleanup() {
        for step in [
            "database startup",
            "web startup",
            "WP-CLI installation",
            "WP-CLI import",
        ] {
            let error = setup_error(step)(ContainerError::Exited {
                status: "exited (1)".into(),
                waited: Duration::from_secs(43),
                log: "private-marker".into(),
            });
            let text = error.to_string();
            assert!(matches!(error, ModuleError::Precondition(_)));
            assert!(text.contains(step) && text.contains("stopped after 43s"));
            assert!(text.contains("Engine status exited (1)"));
            assert!(!text.contains("private-marker"));
            assert!(matches!(
                setup_error(step)(ContainerError::Exec {
                    runtime: "docker".into(),
                    source: crate::runtime_exec::ExecError::Cancelled,
                }),
                ModuleError::Cancelled
            ));
            assert!(
                matches!(setup_error(step)(ContainerError::Cleanup("owner label".into())),
                ModuleError::Workload(detail) if detail == "owner label")
            );
        }
    }

    #[test]
    fn the_module_id_is_valid() {
        assert!(ModuleId::new(MODULE_ID).is_ok());
    }

    #[test]
    fn partial_response_series_are_disclosed_without_losing_the_timings() {
        let mut metrics = vec![];
        let mut warnings = vec![];
        push_distribution(
            &mut metrics,
            &mut warnings,
            WARM,
            "warm",
            vec![10.0; REQUESTS - 1],
        );
        assert_eq!(metrics[0].samples.len(), REQUESTS - 1);
        assert_eq!(warnings[0].metric_key.as_deref(), Some("origin.warm"));
        assert!(warnings[0].code.degrades_result());
        warnings.clear();
        push_distribution(
            &mut metrics,
            &mut warnings,
            ADMIN,
            "admin",
            vec![10.0; REQUESTS],
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_manifest_discloses_that_there_is_no_cache() {
        // The methodology's own words: "WordPress performance without a cache
        // disclosure is meaningless." This is the one manifest claim that is
        // load-bearing for whether the numbers may be quoted at all.
        let manifest = WordpressSite::new().manifest;
        assert!(
            manifest
                .limitations
                .iter()
                .any(|note| note.contains("NO page cache and NO object cache")),
            "the absence of a cache must be declared, not inferred"
        );
        for key in ["object_cache", "page_cache", "opcache"] {
            assert!(
                manifest.comparability.contains(&key.to_string()),
                "{key} must be a comparability key"
            );
        }
        // And the cold/warm pair must say what it is not, because the obvious
        // reading of those two names is the one this module does not measure.
        assert!(manifest
            .limitations
            .iter()
            .any(|note| note.contains("NOT a cached-versus-uncached pair")));
    }

    #[test]
    fn the_manifest_admits_what_it_costs_and_what_it_runs() {
        let manifest = WordpressSite::new().manifest;
        assert_eq!(manifest.safety_class, SafetyClass::ProvisionsServices);
        assert_eq!(manifest.max_network_bytes, 0);
        let params = ModuleParams::for_profile(darcbench_protocol::Profile::Standard);
        assert_eq!(
            WordpressSite::new().estimated_peak_memory_bytes(&params),
            3 * 1024 * 1024 * 1024
        );
        assert!(manifest.max_bytes_written > 0);
        assert!(manifest
            .validation
            .iter()
            .any(|note| note.contains("verified before anything is timed")));
    }

    #[test]
    fn a_partial_import_is_read_as_one() {
        // The script prints a fixed shape so this can be compared rather than
        // trusted. Every field has to arrive or the whole line is refused: a
        // parse that found two of three and defaulted the last would silently
        // accept an import of the wrong corpus.
        let checksum = "af82".repeat(16);
        let receipt = format!("DARCBENCH_IMPORT posts=312 comments=772 checksum={checksum}");
        let good = parse_import(&format!("noise\n{receipt}\r\n")).expect("parses");
        assert_eq!(good.posts, 312);
        assert_eq!(good.comments, 772);
        assert_eq!(good.checksum, checksum);
        for invalid in [
            format!("{receipt}\n{receipt}"),
            format!("DARCBENCH_IMPORT?\n{receipt}"),
            format!("{receipt}\ntrailing text"),
            format!("{receipt} extra_field=1"),
            format!("{receipt} posts=312"),
            receipt.replace("IMPORT ", "IMPORT_2 "),
            receipt.replace("312", "312 posts=312"),
            receipt.replace("312", "+312"),
            receipt.replace("312", "0312"),
            receipt.replace("312", "123456789012345678901234567890"),
            receipt.replace("772", "7.0"),
            receipt.replace(&checksum, "abc"),
            receipt.replace(&checksum, &checksum.to_uppercase()),
            receipt.replace(&checksum, &"x".repeat(64)),
            receipt.replace(&checksum, &"a".repeat(65)),
        ] {
            assert!(parse_import(&invalid).is_none());
        }

        assert!(parse_import("DARCBENCH_IMPORT posts=1 comments=2\n").is_none());
        assert!(parse_import("DARCBENCH_IMPORT comments=2 checksum=a\n").is_none());
        assert!(parse_import("").is_none());
        assert!(parse_import("Error: could not connect\n").is_none());
    }

    #[test]
    fn a_redirect_is_never_read_as_a_fast_page() {
        // The failure this prevents is the most attractive one in the module:
        // an unauthenticated wp-admin request is a 302 with no body, which is
        // the fastest response the site can produce and a measurement of
        // nothing at all.
        let (status, body, _) =
            parse_response(b"HTTP/1.1 302 Found\r\nLocation: /wp-login.php\r\n\r\n")
                .expect("parses");
        assert_eq!(status, 302);
        assert_eq!(body, 0);

        let (status, body, cookies) = parse_response(
            b"HTTP/1.1 200 OK\r\nSet-Cookie: wordpress_logged_in_x=y; path=/; HttpOnly\r\n\
              Set-Cookie: wp-settings=1; path=/\r\n\r\n<html>hello</html>",
        )
        .expect("parses");
        assert_eq!(status, 200);
        // `<html>hello</html>`, which is the whole point of counting from the
        // blank line rather than trusting a `Content-Length` the server may
        // not have sent.
        assert_eq!(body, 18);
        // Only the name=value pair; the attributes are a browser's business.
        assert_eq!(cookies, vec!["wordpress_logged_in_x=y", "wp-settings=1"]);
    }

    #[test]
    fn admin_passwords_are_fresh_and_safe_as_form_fields() {
        let first = admin_password().unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, admin_password().unwrap());
        let args = install_command("--url=http://127.0.0.1:49152", "--admin_user=fixture");
        assert!(args.contains(&"--prompt=admin_password"));
        assert!(args
            .iter()
            .all(|arg| !arg.starts_with("--admin_password=") && !arg.contains(&first)));
    }

    #[test]
    fn a_deadline_or_cancellation_before_admission_prevents_connect_and_login() {
        use crate::module::NullReporter;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let reporter = NullReporter::default();
        let client = Client {
            address: listener.local_addr().unwrap(),
            reporter: &reporter,
        };
        assert!(!client.capacity_request(Instant::now()));
        reporter.cancel();
        assert!(matches!(
            series(&client, "/", &[], true),
            Err(ModuleError::Cancelled)
        ));
        assert!(WordpressSite::new().log_in(&client, "fixture").is_none());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn a_cookie_cannot_introduce_another_header_or_ambiguous_length() {
        for head in [
            "HTTP/1.0 0200 OK",
            "HTTP/1.1 200 OK\r\nContent-Length : 7",
            "HTTP/1.1 200 OK\r\nContent-Length: +7",
            "HTTP/1.1 200 OK\r\nSet-Cookie: wordpress_x=a\rX-Test: b",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked",
        ] {
            assert!(parse_response(format!("{head}\r\n\r\nexample").as_bytes()).is_none());
        }
    }

    #[test]
    fn a_truncated_response_is_not_a_response() {
        // No blank line means the head never ended, so there is no status to
        // read and no body length to believe. Returning `None` is what keeps a
        // connection that died mid-header out of the distribution.
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Type: text/html").is_none());
        assert!(parse_response(b"").is_none());
        assert!(parse_response(b"HTTP/1.0 200 OK\r\nContent-Length: 12\r\n\r\nshort").is_none());
        assert!(parse_response(
            b"HTTP/1.0 200 OK\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\na"
        )
        .is_none());
        assert!(parse_response(b"HTTP/1.0 200 OK\r\nContent-Length: 1\r\n\r\na").is_some());
    }
}
