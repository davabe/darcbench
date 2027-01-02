//! The DARCBench agent binary.
//!
//! See `docs/ARCHITECTURE.md` for how the pieces fit together and
//! `docs/THREAT-MODEL.md` for why the server is shaped the way it is.

// These macros panic when the terminal or the reader has gone, and a release
// build aborts on a panic. `cli.rs` has the replacements.
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

mod artifacts;
mod attempts;
mod cli;
mod completions;
mod config;
mod connected;
mod event_bytes;
mod evidence_cost;
mod external;
mod follow;
mod index;
mod memory_scope;
mod preflight;
mod proxy;
mod runner;
mod samples;
mod server;
mod status_output;
mod strict;
mod summary;
mod tui;
mod ui;

use std::future::{Future, IntoFuture};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use darcbench_inventory::{memory::format_bytes as human_bytes, Inventory, RedactionPolicy};
use darcbench_protocol::RunState;
use darcbench_report::{verify_offline, AgentKey, AuthenticatedBundle, BundleMeta};
use tokio_util::sync::CancellationToken;

use cli::{noteln, outln, Cli, Command, ProxyCommand, Style};
use config::{AccessToken, AgentConfig};
use runner::{RunManager, AGENT_VERSION};

fn main() -> Result<()> {
    let cli = Cli::try_parse()
        .and_then(Cli::checked_output)
        .unwrap_or_else(|e| e.exit());
    init_logging(&cli);

    let mut builder = if matches!(
        cli.command,
        Some(Command::Run { .. } | Command::Serve { .. })
    ) {
        // Module parallelism is chosen separately, from the measured CPU
        // allocation. The scheduler handles control and monitoring only.
        let workers = scheduler_workers()
            .context("cannot start the agent workers. Check process, thread and memory limits")?;
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(workers);
        builder
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = builder
        .enable_all()
        .build()
        .context("could not start the async runtime")?;

    let exit = runtime.block_on(dispatch(cli));
    match exit {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let _ = writeln!(io::stderr(), "darcbench: {error:#}");
            std::process::exit(1);
        }
    }
}

/// Tokio can panic when starting a worker or the first blocking task.
/// Probe the scheduler, workload and watchdog slots together before
/// opening state. Capacity may still change after the check.
fn scheduler_workers() -> io::Result<usize> {
    let parallel = std::thread::available_parallelism().is_ok_and(|n| n.get() > 1);
    let gate = std::sync::Mutex::new(());
    std::thread::scope(|scope| {
        // Dropping the lock releases all probes, including on early return.
        let _held = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let probe = || std::thread::Builder::new().spawn_scoped(scope, || drop(gate.lock()));
        // One scheduler and two blocking tasks can run concurrently.
        // A second scheduler is useful when there is room for it.
        for _ in 0..3 {
            probe()?;
        }
        Ok(if parallel && probe().is_ok() { 2 } else { 1 })
    })
}

fn init_logging(cli: &Cli) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_new(&cli.log).unwrap_or_else(|_| EnvFilter::new("warn"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        // Logs go to stderr so `--json` output on stdout stays a clean document.
        .with_writer(std::io::stderr)
        // Reporting a failed write there would use `eprintln!`, and abort a
        // run that is signing its results after the terminal has gone.
        .log_internal_errors(false);
    if cli.json {
        builder.json().init();
    } else {
        builder.with_ansi(!cli.no_color).init();
    }
}

async fn dispatch(mut cli: Cli) -> Result<i32> {
    let style = Style::new(
        !cli.no_color && !cli.json && std::io::IsTerminal::is_terminal(&std::io::stdout()),
    );
    let state_dir = cli.home.clone().unwrap_or_else(config::default_state_dir);
    let command = cli.command.take();

    match command {
        None => {
            // Bare `darcbench` is the friendly path: inspect, explain, and
            // point at the next command. It never starts a benchmark on its
            // own, because a bare invocation must be safe on a production box.
            print_welcome(&style, &state_dir);
            Ok(0)
        }
        Some(Command::Completions { shell }) => completions::print(shell, cli.json),
        Some(Command::Connect(action)) => {
            let output = connected::run(action, &state_dir).await?;
            outln!("{output}");
            Ok(0)
        }
        Some(Command::Doctor(args)) => {
            doctor(&cli, &style, &state_dir, runner::RunPlan::from_cli(args)?)
        }
        Some(Command::Inspect { include_sensitive }) => inspect(&cli, include_sensitive),
        Some(Command::Serve {
            port,
            bind,
            token,
            token_file,
        }) => {
            let fixed = match (token, token_file) {
                (None, Some(path)) => {
                    Some(AccessToken::read_file(&path).context("could not load --token-file")?)
                }
                (Some(value), None) => Some(AccessToken::configured(value)?),
                (None, None) => None,
                (Some(_), Some(_)) => anyhow::bail!("supply only one dashboard credential"),
            };
            serve(&cli, &style, state_dir, port, &bind, fixed).await
        }
        Some(Command::Run {
            plan,
            force,
            output,
            local_control,
        }) => {
            run(
                &cli,
                &style,
                state_dir,
                runner::RunPlan::from_cli(plan)?,
                force,
                output,
                local_control,
            )
            .await
        }
        Some(Command::Proxy(action)) => match action {
            ProxyCommand::Preview {
                server,
                port,
                location,
            } => proxy::preview(&cli, &style, &server, port, &location),
            ProxyCommand::Apply {
                server,
                port,
                location,
                confirm,
            } => proxy::apply(&cli, &style, &state_dir, &server, port, &location, confirm),
            ProxyCommand::Rollback { confirm, force } => {
                proxy::rollback(&cli, &style, &state_dir, confirm, force)
            }
            ProxyCommand::Verify { server } => proxy::verify(&cli, &style, &server),
            ProxyCommand::Status => proxy::status(&cli, &style, &state_dir),
        },
        Some(Command::WebTarget { bind, tls, minutes }) => {
            external::web_target(&cli, &style, &state_dir, &bind, tls, minutes)
        }
        Some(Command::WebDrive {
            ticket,
            shape,
            rate,
            seconds,
            connections,
        }) => external::web_drive(
            &cli,
            &style,
            &ticket,
            shape.as_deref(),
            rate,
            seconds,
            connections,
        ),
        Some(Command::Status { live: true, .. }) => {
            runner::control::request(&state_dir, cli.json, None).await
        }
        Some(Command::Cancel { run_id }) => {
            runner::control::request(&state_dir, cli.json, Some(run_id)).await
        }
        Some(Command::Status { limit, .. }) => status(&cli, &style, &state_dir, limit),
        Some(Command::Compare {
            baseline,
            candidate,
            scope,
            recordings,
        }) => compare(
            &cli, &style, &state_dir, &baseline, &candidate, scope, recordings,
        ),
        Some(Command::Prune {
            older_than_days,
            keep_last,
            confirm,
        }) => prune(
            &cli,
            &style,
            &state_dir,
            crate::index::RetentionPolicy {
                older_than_days,
                keep_last,
            },
            confirm,
        ),
        Some(Command::Report {
            run_id,
            html,
            diagnostics,
            summary,
            score,
            sheet,
            timeline,
            external_above,
            samples,
            cycle,
        }) => {
            if sheet {
                summary::report(&state_dir, run_id, summary::View::Sheet)
            } else if score {
                summary::report(&state_dir, run_id, summary::View::Score { json: cli.json })
            } else if let Some(selection) = samples {
                summary::report(
                    &state_dir,
                    run_id,
                    summary::View::Samples {
                        selection: &selection,
                        cycle: cycle.unwrap_or(0),
                        json: cli.json,
                    },
                )
            } else if timeline {
                summary::report(
                    &state_dir,
                    run_id,
                    summary::View::Timeline {
                        json: cli.json,
                        external_above,
                    },
                )
            } else if summary {
                summary::report(&state_dir, run_id, summary::View::Summary)
            } else {
                report(&cli, &state_dir, run_id, html, diagnostics)
            }
        }
        Some(Command::Verify {
            path,
            events,
            require_complete,
        }) => verify(&cli, &style, &path, events.as_deref(), require_complete),
        Some(Command::Uninstall { confirm }) => uninstall(&cli, &style, &state_dir, confirm),
    }
}

/// The wordmark, split so the three parts can be coloured separately.
///
/// Identical treatment to the live dashboard's header (`crate::tui`): cyan
/// `DARC`, violet separator, bright `BENCH`. The product should not change
/// appearance depending on which of its own surfaces you are looking at.
fn brand(style: &Style) -> String {
    format!(
        "{}{}{}",
        style.cyan(&style.bold("DARC")),
        style.magenta("//"),
        style.bold("BENCH")
    )
}

/// A section heading. Dim and upper-case rather than a rule of dashes, which
/// costs a whole line to say less.
fn heading(style: &Style, text: &str) -> String {
    style.dim(&style.bold(text))
}

/// Terminal width, when there is a terminal to ask.
///
/// `None` when output is redirected, and callers must then leave text
/// unwrapped. Hard-wrapping into a pipe would put newlines in the middle of
/// sentences that somebody is about to `grep`, which is worse than a long line.
fn terminal_width(style: &Style) -> Option<usize> {
    if !style.is_enabled() {
        return None;
    }
    ratatui::crossterm::terminal::size()
        .ok()
        .map(|(width, _)| usize::from(width))
}

/// Word-wraps `text` to `width` columns, hanging-indented by `indent`.
///
/// Preflight findings are written as prose and several run past two hundred
/// characters - the storage-wear disclosure is a small paragraph. Printed flat
/// they wrap at the terminal edge back to column zero, so the continuation sits
/// under the severity badge and the message stops looking like one field.
///
/// Words longer than the available width are emitted on their own line rather
/// than split: the long tokens here are paths and identifiers, and a path
/// broken across a line boundary cannot be copied.
fn wrap_indented(text: &str, width: usize, indent: usize) -> Vec<String> {
    let available = width.saturating_sub(indent).max(20);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.chars().count() + 1 + word.chars().count() <= available {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn print_welcome(style: &Style, state_dir: &std::path::Path) {
    outln!();
    outln!("  {}", brand(style));
    outln!(
        "  {}",
        style.dim("Deployment · Application · Runtime · Compute")
    );
    outln!();

    // One label width for every key/value line on the screen, so the values
    // form a single column the eye can run down.
    const LABEL: usize = 16;
    for (label, value) in [
        ("agent", AGENT_VERSION.to_string()),
        ("state", cli::path_label(state_dir)),
        (
            "scoring model",
            darcbench_scoring::SCORING_MODEL_VERSION.to_string(),
        ),
    ] {
        outln!("  {}{value}", cli::pad(&style.dim(label), label, LABEL));
    }
    outln!(
        "  {}{}",
        cli::pad(&style.dim(""), "", LABEL),
        style.yellow("uncalibrated - development output")
    );
    outln!();

    outln!("  {}", heading(style, "COMMANDS"));
    // The command column is padded to a fixed width so the descriptions line
    // up; `darcbench run --profile quick` is the longest and sets it.
    const COMMAND: usize = 32;
    for (command, description) in [
        ("darcbench doctor", "check this machine is ready"),
        ("darcbench inspect", "print the system inventory"),
        ("darcbench serve", "open the browser dashboard"),
        (
            "darcbench run --profile quick",
            "benchmark from the terminal",
        ),
    ] {
        outln!(
            "    {}{}",
            cli::pad(&style.cyan(command), command, COMMAND),
            style.dim(description)
        );
    }
    outln!();
    outln!(
        "  {}",
        style.dim("A bare `darcbench` never starts a benchmark. Pick a command above.")
    );
    outln!();
}

fn doctor(
    cli: &Cli,
    style: &Style,
    state_dir: &std::path::Path,
    plan: runner::RunPlan,
) -> Result<i32> {
    let build = BundleMeta::new(AGENT_VERSION);
    let inventory = Inventory::collect();
    let registry = darcbench_modules::Registry::builtin();
    let thermals = darcbench_inventory::TelemetrySampler::new().cpu_thermals();
    let (result, params) = plan.preview_with_params(&registry, state_dir, &inventory, thermals);
    let temperature = thermals.cpu_temp_c;
    let memory_plan = plan
        .modules()
        .iter()
        .any(|id| id.as_str() == darcbench_modules::memory_bandwidth::MODULE_ID)
        .then(|| memory_scope::MemoryScope::observe(&inventory.cpu, &params));
    if cli.json {
        // A prerelease can keep its agent version across workload revisions.
        // Let offline callers verify the selected contracts before load.
        let module_versions: std::collections::BTreeMap<_, _> = plan
            .modules()
            .iter()
            .filter_map(|id| {
                let module = registry.get(id)?;
                Some((id.as_str(), module.manifest().version.clone()))
            })
            .collect();
        outln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "agent_version": AGENT_VERSION,
                "agent_build_hash": build.agent_build_hash,
                "build_target": build.build_target,
                "build_profile": build.build_profile,
                "state_dir": artifacts::json_path(state_dir),
                "ui_bundled": ui::has_bundled_ui(),
                "scoring_model": darcbench_scoring::SCORING_MODEL_VERSION,
                "scoring_calibrated": false,
                "profile": plan.profile(),
                "workload_profile": plan.workload(),
                "cpu_temp_c": temperature,
                "cpu_critical_margin_c": thermals.cpu_critical_margin_c,
                "cpu_critical_margin_partial": thermals.cpu_critical_margin_partial,
                "cpu_core_coverage": thermals.cpu_core_coverage,
                "effective_cpus": inventory.cpu.logical_cpus,
                "worker_limit": inventory.cpu.logical_cpus,
                "affinity_cpus": inventory.cpu.affinity_cpu_count,
                "affinity_topology": inventory.cpu.affinity_topology(),
                "proc_stat_cpus": inventory.cpu.proc_stat_cpu_count,
                "cgroup_cpu_quota": inventory.platform.cgroup_cpu_limit,
                "cgroup_cpu_budgets": inventory.platform.cgroup_cpu_budgets,
                "memory_capacity": inventory.memory_capacity(),
                "memory_plan": memory_plan,
                "md_raid": inventory.storage.md_raid,
                "production_indicators": {
                    "hosting_panel": !inventory.software.panels.is_empty(),
                    "service_listener": inventory.software.has_service_listener(),
                },
                "modules": plan.modules(),
                "module_versions": module_versions,
                "preflight": result,
                "gaps": inventory.gaps,
            }))?
        );
        return Ok(if result.passed { 0 } else { 2 });
    }

    // One label width across all three sections, so every value on the screen
    // lands in the same column regardless of which group it belongs to.
    const LABEL: usize = 17;
    let row = |label: &str, value: &str| {
        outln!("  {}{value}", cli::pad(&style.dim(label), label, LABEL));
    };

    outln!();
    outln!("  {}  {}", brand(style), style.dim("doctor"));
    outln!();

    outln!("  {}", heading(style, "AGENT"));
    row("version", AGENT_VERSION);
    row("build target", &build.build_target);
    row("build profile", &build.build_profile);
    row(
        "executable",
        build.agent_build_hash.as_deref().unwrap_or("unavailable"),
    );
    row("state directory", &cli::path_label(state_dir));
    row(
        "bundled web UI",
        if ui::has_bundled_ui() {
            "yes"
        } else {
            "no (built-in console will be served)"
        },
    );
    row(
        "scoring model",
        &format!(
            "{} {}",
            darcbench_scoring::SCORING_MODEL_VERSION,
            style.yellow("uncalibrated")
        ),
    );
    outln!();

    outln!("  {}", heading(style, "MACHINE"));
    row("scope", &format!("{:?}", inventory.platform.scope));
    row("cpu", inventory.cpu.model.as_deref().unwrap_or("unknown"));
    row("worker limit", &inventory.cpu.logical_cpus.to_string());
    let count = |n: Option<usize>| n.map_or_else(|| "unknown".into(), |n| n.to_string());
    row("affinity cpus", &count(inventory.cpu.affinity_cpu_count));
    row(
        "affinity cores",
        &inventory.cpu.affinity_topology().map_or_else(
            || "unknown".into(),
            |t| {
                format!(
                    "{} ({})",
                    t.reported_cores,
                    if t.includes_siblings {
                        "includes siblings"
                    } else {
                        "one logical CPU per core"
                    }
                )
            },
        ),
    );
    row("counter cpus", &count(inventory.cpu.proc_stat_cpu_count));
    row("cpu quota", &inventory.cpu_quota_description());
    row(
        "cpu temperature",
        &temperature
            .map(|value| format!("{value:.1} °C"))
            .unwrap_or_else(|| "unavailable".into()),
    );
    if let Some(margin) = thermals.cpu_critical_margin_c {
        row(
            "critical margin",
            &format!("{margin:.1} °C (lowest paired sensor)"),
        );
    }
    for (label, value) in inventory.memory_capacity().labels() {
        row(label, &value);
    }
    outln!();

    outln!(
        "  {}  {}",
        heading(style, "PLANNED RUN"),
        style.dim("(this is an estimate, nothing has run)")
    );
    // Risk is the field an operator decides on, so it carries the only colour
    // in this group and is graded rather than merely printed.
    let risk = format!("{:?}", result.risk);
    let risk_painted = match result.risk {
        darcbench_protocol::events::RiskClass::Safe => style.green(&risk),
        darcbench_protocol::events::RiskClass::ModerateLoad => style.cyan(&risk),
        darcbench_protocol::events::RiskClass::HeavyLoad => style.yellow(&risk),
        _ => style.red(&risk),
    };
    row("profile", plan.profile().as_str());
    row("workload", plan.workload().as_str());
    row(
        "modules",
        &plan
            .modules()
            .iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    );
    row("risk class", &risk_painted);
    if let Some(memory) = memory_plan {
        row(
            "memory buffers",
            &format!(
                "{} single, {} × {} multi",
                human_bytes(memory.single_bytes),
                memory.threads,
                human_bytes(memory.multi_bytes_per_thread)
            ),
        );
        row(
            "cache probe",
            &darcbench_report::measurement::cache_probe(
                memory.cache_bytes,
                memory
                    .cache_review
                    .as_ref()
                    .map(|r| r.shared_l2_bytes_per_worker),
            ),
        );
        match memory.cache_review {
            Some(r) => {
                row(
                    "LLC domains",
                    &format!(
                        "{} visible, up to {} at once",
                        r.last_level_domains,
                        human_bytes(r.concurrent_llc_bytes)
                    ),
                );
                if r.multi_small || r.single_small || r.cache_may_spill {
                    row(
                        "cache scope",
                        "working sets may cross their intended cache boundaries",
                    );
                }
            }
            None => row("LLC domains", "unavailable · cache coverage uncertain"),
        }
    }
    row("time", &format!("~{} s", result.estimated_duration_s));
    // Space and wear are different costs and both belong on this screen: the
    // first is what has to be free, the second is flash endurance spent
    // permanently. `docs/BENCHMARK-METHODOLOGY.md` requires both before a
    // storage run.
    row("disk space", &human_bytes(result.estimated_bytes_written));
    row(
        "peak memory",
        &human_bytes(result.estimated_peak_memory_bytes),
    );
    row("HTTP limit", &human_bytes(result.estimated_network_bytes));
    if result.estimated_write_volume_bytes > 0 {
        row(
            "disk writes",
            &format!(
                "{} in total {}",
                human_bytes(result.estimated_write_volume_bytes),
                style.dim("(flash endurance)")
            ),
        );
    }

    if !result.findings.is_empty() {
        outln!();
        outln!("  {}", heading(style, "FINDINGS"));
        for finding in &result.findings {
            let (label, colour): (&str, fn(&Style, &str) -> String) = match finding.severity {
                darcbench_protocol::events::Severity::Error => ("ERROR", |s, t| s.red(t)),
                darcbench_protocol::events::Severity::Warning => ("WARN", |s, t| s.yellow(t)),
                darcbench_protocol::events::Severity::Info => ("INFO", |s, t| s.dim(t)),
            };
            // A blocking finding is the reason the whole command exits 2, so it
            // says so on its own line rather than leaving the reader to infer
            // it from the verdict at the bottom.
            let blocking = if finding.blocking {
                format!(" {}", style.red("[blocking]"))
            } else {
                String::new()
            };
            // 4 leading spaces + the two padded columns + their separators.
            const MESSAGE_COLUMN: usize = 4 + 5 + 1 + 22 + 1;
            let body = match terminal_width(style) {
                Some(width) => wrap_indented(&finding.message, width, MESSAGE_COLUMN),
                None => vec![finding.message.clone()],
            };
            let mut lines = body.iter();
            let first = lines.next().map(String::as_str).unwrap_or_default();
            outln!(
                "    {} {} {first}{blocking}",
                cli::pad(&colour(style, label), label, 5),
                cli::pad(&style.dim(&finding.check), &finding.check, 22),
            );
            for line in lines {
                outln!("{}{line}", " ".repeat(MESSAGE_COLUMN));
            }
        }
    }

    if !inventory.gaps.is_empty() {
        outln!();
        outln!("  {}", heading(style, "NOT EXPOSED BY THIS PLATFORM"));
        for gap in &inventory.gaps {
            outln!(
                "    {} {}",
                cli::pad(&style.dim(&gap.field), &gap.field, 22),
                style.dim(&gap.reason)
            );
        }
    }

    outln!();
    if result.passed {
        outln!(
            "  {} ready to benchmark",
            style.green(&style.invert(" PASS "))
        );
        outln!();
        Ok(0)
    } else {
        outln!(
            "  {} preflight would refuse to start; see the findings above",
            style.red(&style.invert(" BLOCKED "))
        );
        outln!();
        Ok(2)
    }
}

fn inspect(cli: &Cli, include_sensitive: bool) -> Result<i32> {
    let inventory = Inventory::collect();
    let policy = if include_sensitive {
        RedactionPolicy::Reveal
    } else {
        RedactionPolicy::Redact
    };
    let value =
        darcbench_inventory::redact::with_policy(policy, || serde_json::to_value(&inventory))?;
    let payload = serde_json::json!({
        "inventory": value,
        "memory_capacity": inventory.memory_capacity(),
        "redacted": !include_sensitive,
        "performance_digest": inventory.performance_digest(),
    });
    if cli.json {
        outln!("{}", serde_json::to_string(&payload)?);
    } else {
        outln!("{}", serde_json::to_string_pretty(&payload)?);
    }
    Ok(0)
}

async fn serve(
    cli: &Cli,
    style: &Style,
    state_dir: std::path::PathBuf,
    port: u16,
    bind: &str,
    token: Option<AccessToken>,
) -> Result<i32> {
    let port = config::validate_port(port).map_err(|e| anyhow::anyhow!(e))?;
    let ip: IpAddr = bind
        .parse()
        .with_context(|| format!("`{bind}` is not an IP address"))?;
    let address = SocketAddr::new(ip, port);

    // Refuse to bind a port something else is already using, rather than
    // racing it. On a hosting server the incumbent is somebody's website.
    let inventory = Inventory::collect();
    if inventory.software.port_is_occupied(port) {
        anyhow::bail!(
            "port {port} already has a listener. DARCBench never displaces an existing \
             service; choose another port with --port."
        );
    }

    // The inventory is a snapshot and omits sockets bound before listen().
    // Win the actual bind before creating a key or reconciling old results.
    // No request is accepted or URL printed until startup succeeds.
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("could not bind {address}"))?;

    config::prepare_state_dir(&state_dir).context("refusing unsafe agent state directory")?;
    let _state = artifacts::state_lock(&state_dir, false)?;
    let key = Arc::new(
        AgentKey::load_or_create(&state_dir.join("agent.key"))
            .context("could not load or create the agent signing key")?,
    );
    config::mark_state_dir(&state_dir).context("could not mark the agent state directory")?;

    let generated = token.is_none();
    let access_token = match token {
        Some(value) => value,
        None => AccessToken::generate().context("could not generate an access token")?,
    };

    let config = AgentConfig {
        bind: address,
        state_dir: state_dir.clone(),
        bootstrap: generated.then(|| access_token.clone()),
        non_loopback_requested: !ip.is_loopback(),
    };
    tracing::info!(
        state_dir = %cli::path_label(&config.state_dir),
        non_loopback = config.non_loopback_requested,
        "agent configured"
    );

    // Rebuilding a stale index can parse every old bundle in the archive.
    // Exclude active measurements, then release before serving any clients.
    let startup = artifacts::history_lock(&state_dir).context(
        "state busy or unavailable during dashboard startup. Retry after the active operation",
    )?;
    let manager = Arc::new(RunManager::new(state_dir, key));
    // Once, at startup, before anything can ask for a run list. This is what
    // lets a fresh `serve` show the runs a previous process executed, and what
    // drops rows for directories an operator has deleted by hand.
    manager.reconcile_index();
    match artifacts::interrupted(&config.state_dir) {
        Ok(found) => warn_interrupted(style, found.as_deref()),
        Err(error) => tracing::warn!(%error, "could not check for interrupted runs"),
    }
    drop(startup);
    let app = server::router(server::AppState {
        manager: manager.clone(),
        token: access_token,
        session: AccessToken::generate().context("could not generate a read-only session")?,
        loopback_only: config.is_loopback(),
    });

    let signal = shutdown_signal().context("could not register dashboard shutdown signals")?;

    let mut out = io::stdout();
    if cli.json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(&serde_json::json!({
                "listening": address.to_string(),
                "url": config.dashboard_url(),
                "token_generated": generated,
                "loopback_only": config.is_loopback(),
                "ui_bundled": ui::has_bundled_ui(),
            }))?
        )?;
    } else {
        writeln!(out, "{}", style.bold("DARC//BENCH agent"))?;
        writeln!(out)?;
        writeln!(out, "  Dashboard  {}", style.cyan(&config.dashboard_url()))?;
        if !generated {
            writeln!(
                out,
                "  Append #token= with your URL-encoded fixed token in a trusted browser."
            )?;
        }
        writeln!(out)?;
        if config.is_loopback() {
            writeln!(
                out,
                "  {}",
                style.dim("Bound to loopback. From another machine, forward the port:")
            )?;
            writeln!(
                out,
                "  {}",
                style.dim(&format!(
                    "    ssh -N -L {port}:127.0.0.1:{port} user@this-server"
                ))
            )?;
        } else {
            writeln!(
                out,
                "  {} bound to {ip}, which is reachable beyond this machine.",
                style.yellow("WARNING:")
            )?;
            writeln!(
                out,
                "  {}",
                style.yellow(
                    "  The token is the only thing protecting it and it travels in clear over \
                     plain HTTP. Put it behind TLS, or prefer an SSH tunnel to loopback."
                )
            )?;
        }
        writeln!(out)?;
        writeln!(
            out,
            "  {}",
            style.dim("Ctrl-C to stop. No benchmark starts until you ask for one.")
        )?;
    }
    let drain = CancellationToken::new();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(drain.clone().cancelled_owned())
        .into_future();
    tokio::pin!(server);
    let stop = async {
        signal.await;
        drain.cancel();
    };
    // A live SSE stream may itself be waiting for the terminal run event.
    // Give slow connections a bounded grace period only after workload cleanup.
    let result = match supervise(&manager, stop, &mut server).await {
        Some(result) => result,
        None => tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .context("dashboard connections did not close within the shutdown grace period")?,
    };
    result.context("the dashboard server stopped unexpectedly")?;

    if !cli.json {
        writeln!(out, "\n{}", style.dim("Agent stopped."))?;
    }
    Ok(0)
}

/// `nohup` ignores the signal before starting us. Registering a handler would
/// quietly undo that request.
#[cfg(unix)]
fn hangup_is_ignored() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .as_deref()
        .and_then(ignored_signals)
        .is_some_and(|mask| mask & 1 != 0)
}

/// Bit `n - 1` stands for signal `n`.
#[cfg(unix)]
fn ignored_signals(status: &str) -> Option<u64> {
    let mask = status.lines().find_map(|l| l.strip_prefix("SigIgn:"))?;
    u64::from_str_radix(mask.trim(), 16).ok()
}

/// Register the handlers synchronously before any workload can start.
///
/// A dropped SSH session sends a hangup. By default that kills the process on
/// the spot, with an hour of measurements still unsigned in memory.
#[cfg(unix)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = if hangup_is_ignored() {
        None
    } else {
        Some(signal(SignalKind::hangup())?)
    };
    Ok(async move {
        let hung_up = async {
            match &mut hangup {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
            _ = hung_up => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// A signal, a failed terminal and a stopped dashboard all require the same
/// cleanup. Keep the state lease until the worker reports a terminal state.
async fn supervise<T>(
    manager: &RunManager,
    signal: impl Future<Output = ()>,
    task: impl Future<Output = T>,
) -> Option<T> {
    let result = tokio::select! {
        () = signal => None,
        result = task => Some(result),
    };
    manager.shutdown().await;
    result
}

/// The CLI can be the last reader of a failed publication. Show the local
/// diagnosis even when no report exists. Keep partial scores in the evidence.
fn write_run_outcome(out: &mut impl Write, bundle: &darcbench_report::Bundle) -> io::Result<()> {
    writeln!(out, "  run          {}", bundle.run.run_id)?;
    writeln!(out, "  state        {:?}", bundle.run.state)?;
    writeln!(out, "  verdict      {:?}", bundle.verdict.state)?;
    if let Some(reason) = &bundle.run.stopped_because {
        writeln!(
            out,
            "  reason       {}",
            reason.replace(char::is_control, " ")
        )?;
    }
    if !bundle.source_allows_scores() {
        return writeln!(out, "  Scores withheld for an incomplete or invalid run.");
    }
    write_score_summary(out, &bundle.scores)
}

fn write_score_summary(
    out: &mut impl Write,
    scores: &darcbench_scoring::ScoreCard,
) -> io::Result<()> {
    use darcbench_report::score_notes;

    if scores.uncalibrated {
        writeln!(
            out,
            "  Provisional scores · {} is uncalibrated",
            scores.scoring_model
        )?;
    }
    writeln!(out, "  {}", score_notes::coverage(scores))?;
    if let Some(note) = score_notes::withheld(scores) {
        writeln!(out, "  {note}")?;
    }
    for (key, value) in &scores.facets {
        writeln!(out, "  {key:<12} {value:.0}  derived facet")?;
    }
    for category in &scores.categories {
        writeln!(
            out,
            "  {:<12} {:.0}  {}",
            category.key.key(),
            category.score,
            score_notes::weight(scores, category),
        )?;
    }
    writeln!(out, "  stability    {}", score_notes::stability(scores))?;
    if let Some(uncapped) = scores.uncapped_total.filter(|_| scores.weak_link_applied) {
        writeln!(out, "  before cap   {uncapped:.2}  weak-link cap applied")?;
    }
    match scores.total {
        Some(total) => writeln!(out, "  total        {total:.0}"),
        None => writeln!(out, "  total        n/a"),
    }
}

fn write_json_line(
    writer: impl Write,
    value: &impl serde::Serialize,
    pretty: bool,
) -> io::Result<()> {
    let mut out = io::BufWriter::new(writer);
    if pretty {
        serde_json::to_writer_pretty(&mut out, value)?;
    } else {
        serde_json::to_writer(&mut out, value)?;
    }
    out.write_all(b"\n")?;
    out.flush()
}

/// Attempt both outputs independently. If publication and the optional
/// export both fail, stdout can be the only copy of the signed diagnosis.
fn emit_run(
    mut out: impl Write,
    bundle: &darcbench_report::Bundle,
    export: Option<artifacts::Export<'_>>,
    json: bool,
    style: &Style,
    published: Option<&std::path::Path>,
) -> Result<()> {
    let extra = export.map(|file| file.write_json(bundle)).transpose();
    if json {
        write_json_line(out, bundle, false)?;
    } else {
        writeln!(out)?;
        write_run_outcome(&mut out, bundle)?;
        if let Some(dir) = published {
            writeln!(out)?;
            writeln!(
                out,
                "  {}",
                style.dim(&format!("Artifacts: {}/", cli::path_label(dir)))
            )?;
        }
    }
    extra.context("could not write the additional --output file")?;
    Ok(())
}

async fn run(
    cli: &Cli,
    style: &Style,
    state_dir: std::path::PathBuf,
    plan: runner::RunPlan,
    force: bool,
    output: Option<std::path::PathBuf>,
    local_control: bool,
) -> Result<i32> {
    let export = output
        .as_deref()
        .map(|path| {
            artifacts::Export::plan(&state_dir, path).context(
                "--output requires a new file in an existing directory outside agent state",
            )
        })
        .transpose()?;
    config::prepare_state_dir(&state_dir).context("refusing unsafe agent state directory")?;
    let _state = artifacts::state_lock(&state_dir, false)?;
    let key = Arc::new(AgentKey::load_or_create(&state_dir.join("agent.key"))?);
    config::mark_state_dir(&state_dir).context("could not mark the agent state directory")?;
    // The CLI writes this run's row after publication. Reading older
    // bundles here would warm the machine just before measurement.
    let startup = artifacts::history_lock(&state_dir)
        .context("state busy or unavailable before starting the benchmark")?;
    let manager = Arc::new(RunManager::new(state_dir.clone(), key));
    drop(startup);

    let dashboard = !cli.json && tui::should_render(style.is_enabled(), cli.no_tui);

    // Plain output and the TUI subscribe after the run has started. Only
    // the JSON command can promise there will be no readers of the live stream.
    let delivery = if cli.json {
        runner::EventDelivery::LogOnly
    } else {
        runner::EventDelivery::Live
    };
    let require_all = plan.require_all();
    let control = local_control
        .then(|| runner::control::bind(&_state))
        .transpose()?;
    let signal = shutdown_signal().context("could not register benchmark shutdown signals")?;
    let handle = manager
        .start_with_delivery(plan, force, delivery)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let observe = async {
        if dashboard {
            tui::drive(handle.clone()).await?;
        } else if !cli.json {
            follow::plain(handle.clone(), style)
                .await
                .context("could not write run progress")?;
        }
        // The terminal event and the state observed by CLI callers must agree.
        handle.wait_for_terminal().await;
        Ok::<(), anyhow::Error>(())
    };
    let watched = runner::control::watch(control, &handle, observe);
    if let Some(result) = supervise(&manager, signal, watched).await {
        result?;
    }

    let bundle = handle
        .bundle()
        .ok_or_else(|| anyhow::anyhow!("the run finished without producing a bundle"))?;

    let published =
        (!cli.json && manager.is_published(&handle)).then(|| manager.run_dir(&handle.id));
    emit_run(
        io::stdout().lock(),
        bundle,
        export,
        cli.json,
        style,
        published.as_deref(),
    )?;
    if require_all && cli.json && handle.state() == RunState::Failed && bundle.modules.is_empty() {
        noteln!("darcbench: no workloads completed. See the run events or use doctor --require-all --json with the same plan for diagnostics.");
    }
    if require_all && handle.state() == RunState::Completed && strict::check(bundle).is_err() {
        noteln!("darcbench: --require-all needs a complete result for every requested module in every cycle, without degradation. See the signed report.");
        return Ok(1);
    }
    Ok(match handle.state() {
        RunState::Completed if !handle.durability_unconfirmed() => 0,
        RunState::Cancelled => 130,
        _ => 1,
    })
}

/// Opens the run index and brings it into agreement with the bundles on disk.
///
/// Idle status and pruning refresh stale rows. This can require reading
/// every bundle after a restore. Call only while holding the corresponding
/// history or operation lease on managed state.
fn open_reconciled_index(
    style: &Style,
    state_dir: &std::path::Path,
) -> (crate::index::RunIndex, bool) {
    let mut reconciled = true;
    let index = match crate::index::RunIndex::open(state_dir.join(crate::index::INDEX_FILE)) {
        Ok(index) => index,
        Err(error) => {
            reconciled = false;
            // Printed, not swallowed. `FutureSchema`'s whole message is written
            // for an operator to read and act on, and a silent fallback to an
            // in-memory index means they never learn the on-disk one is
            // stranded and no longer being maintained.
            noteln!("{}", style.yellow(&error.to_string()));
            crate::index::RunIndex::in_memory()
                .unwrap_or_else(|_| crate::index::RunIndex::unavailable())
        }
    };
    match index.reconcile(&state_dir.join("runs")) {
        Ok(outcome) => {
            if outcome.invalid_keys != 0 {
                reconciled = false;
                noteln!(
                    "{}",
                    style.yellow(&format!(
                        "{} history row(s) have an unreadable run ID. Rebuild the local index before pruning.",
                        outcome.invalid_keys
                    ))
                );
            }
            if !outcome.unreadable.is_empty() {
                reconciled = false;
                // Named because a command that acts on the index - `prune`
                // above all - is acting on a set that does not include these,
                // and "removed 99 runs" reads as complete when 400 were
                // invisible to the policy.
                noteln!(
                    "{}",
                    style.yellow(&format!(
                        "{} run(s) could not be read or authenticated during the index scan. Affected IDs include {}",
                        outcome.unreadable.len(),
                        outcome.unreadable.join(", ")
                    ))
                );
            }
        }
        Err(error) => {
            reconciled = false;
            noteln!(
                "{}",
                style.yellow(&format!(
                    "the run index could not be updated ({error}). Listings may be stale"
                ))
            );
        }
    }
    (index, reconciled)
}

/// On stderr, so a listing piped to another tool stays a listing.
fn warn_interrupted(style: &Style, interrupted: Option<&[artifacts::Interrupted]>) {
    for run in interrupted.unwrap_or_default() {
        for label in &run.container_labels {
            noteln!(
                "{} · check container ownership and activity before cleanup · {label}",
                run.run_id
            );
        }
        noteln!(
            "{}",
            style.yellow(&format!(
                "{} has no result. It was last seen {}. Leftovers: {}",
                run.run_id,
                run.stage,
                run.paths
                    .iter()
                    .map(|path| cli::path_label(path))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        );
    }
}

fn status(cli: &Cli, style: &Style, state_dir: &std::path::Path, limit: usize) -> Result<i32> {
    // Read from the index rather than by parsing every bundle on disk. The scan
    // it replaces opened a complete inventory, every metric and every
    // per-repetition sample to read four fields, once per run.
    let mut interrupted = Some(Vec::new());
    let mut state_busy = false;
    let mut history_checked = true;
    let runs = if state_dir.try_exists()? {
        let _state = artifacts::state_lock(state_dir, false)?;
        if state_dir.join("agent.key").try_exists()? {
            match artifacts::archive_lock(state_dir) {
                Ok(_read) => {
                    let (index, checked) = open_reconciled_index(style, state_dir);
                    history_checked = checked;
                    interrupted = artifacts::interrupted(state_dir)
                        .context("could not check for interrupted runs")?;
                    let runs_dir = state_dir.join("runs");
                    let mut rows = index.list(limit)?;
                    // A partial scan or concurrent restore must not bring
                    // back an older projection of the affected file.
                    rows.retain(|row| {
                        let current = row.run_id.parse().is_ok_and(|id| {
                            artifacts::bundle_metadata(&runs_dir, &id)
                                .is_some_and(|meta| row.matches_file(&meta))
                        });
                        history_checked &= current;
                        current
                    });
                    rows
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    state_busy = true;
                    history_checked = false;
                    interrupted = None;
                    crate::index::RunIndex::cached_runs(
                        state_dir.join(crate::index::INDEX_FILE),
                        limit,
                    )
                    .unwrap_or_else(|_| {
                        noteln!("Cached run list unavailable while the agent is busy.");
                        Vec::new()
                    })
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if cli.json {
        let view = status_output::StatusOutput {
            history_checked,
            interrupted: interrupted.as_deref(),
            runs: &runs,
            state_busy,
        };
        cli::finish_output(write_json_line(io::stdout().lock(), &view, false));
        return Ok(0);
    }
    warn_interrupted(style, interrupted.as_deref());

    if state_busy {
        outln!(
            "{}",
            style.yellow("State busy. Only cached results are shown and they may be stale.")
        );
        if runs.is_empty() {
            outln!("No cached rows available. Retry when the operation has finished.");
            return Ok(0);
        }
    }

    if !history_checked && !state_busy {
        outln!(
            "{}",
            style.yellow("History is incomplete. Check the saved files and retry when idle.")
        );
        if runs.is_empty() {
            return Ok(0);
        }
    }

    if runs.is_empty() {
        outln!(
            "{}",
            style.dim("No completed runs in this state directory.")
        );
        return Ok(0);
    }
    // Cached rows can span different models, categories and verdicts. A
    // relative bar would silently normalize them to a common maximum.
    outln!(
        "{}",
        style.dim(&format!(
            "{:<38} {:<26} {:>8}  {:<12} {:<12} MODEL",
            "RUN", "FINISHED", "TOTAL", "SAVED STATE", "PROFILE"
        ))
    );
    for run in &runs {
        let state = format!("{:?}", run.result_state);
        let coloured_state = match run.result_state {
            darcbench_protocol::ResultState::Invalid => style.red(&state),
            darcbench_protocol::ResultState::Partial | darcbench_protocol::ResultState::Custom => {
                style.yellow(&state)
            }
            _ => style.dim(&state),
        };
        let padded_state = cli::pad(&coloured_state, &state, 12);

        outln!(
            "{:<38} {:<26} {:>8}  {padded_state} {:<12} {}{}",
            run.run_id,
            run.finished_at.to_rfc3339(),
            run.total_score
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into()),
            run.profile,
            run.scoring_model,
            if run.uncalibrated {
                " (provisional)"
            } else {
                ""
            },
        );
    }
    Ok(0)
}

/// `darcbench compare <baseline> <candidate>`.
fn compare(
    cli: &Cli,
    style: &Style,
    state_dir: &std::path::Path,
    baseline: &std::path::Path,
    candidate: &std::path::Path,
    scope: index::ComparisonScope,
    recordings: bool,
) -> Result<i32> {
    let comparison = if recordings {
        index::RunIndex::compare_recordings(baseline, candidate, scope)?
    } else {
        let [Some(baseline), Some(candidate)] = [baseline, candidate]
            .map(|path| path.to_str()?.parse::<darcbench_protocol::RunId>().ok())
        else {
            noteln!(
                "{}",
                style.red("expected two run IDs. Use --recordings for two directories.")
            );
            return Ok(2);
        };
        let _state = artifacts::state_lock(state_dir, false)?;
        let _read = artifacts::archive_lock(state_dir)?;
        let Some(comparison) = index::RunIndex::compare_saved_with_scope(
            &state_dir.join("runs"),
            &baseline,
            &candidate,
            scope,
        )?
        else {
            noteln!(
                "{}",
                style.red("one or both runs are not in this state directory")
            );
            return Ok(2);
        };
        comparison
    };

    if cli.json {
        let mut result = serde_json::json!({
            "scope": scope,
            "inventory_changed": comparison.baseline.environment_digest != comparison.candidate.environment_digest,
            "baseline_inventory": comparison.baseline.environment_digest,
            "candidate_inventory": comparison.candidate.environment_digest,
            "baseline": comparison.baseline.run_id,
            "candidate": comparison.candidate.run_id,
            "baseline_info": comparison.baseline.comparison_summary(),
            "candidate_info": comparison.candidate.comparison_summary(),
            "uncalibrated": comparison.baseline.uncalibrated || comparison.candidate.uncalibrated,
            "comparable": comparison.comparable,
            "comparability_status": comparison.comparability_status.as_str(),
            "incomparable_reasons": comparison.incomparable_reasons,
            "comparability_unknown_reasons": comparison.comparability_unknown_reasons,
            "total": {
                "baseline": comparison.baseline.total_score,
                "candidate": comparison.candidate.total_score,
            },
            "web_latency": comparison.web_latency,
            "metrics": comparison.metric_summaries(),
            "unmatched": comparison.unmatched,
        });
        if recordings {
            result["recordings"] = serde_json::to_value(&comparison.recordings)?;
        }
        outln!("{}", serde_json::to_string(&result)?);
        return Ok(0);
    }

    outln!();
    outln!("  {}  {}", brand(style), style.dim("compare"));
    for (side, info) in &comparison.recordings {
        outln!(
            "    {side} · verified signed bundle and {} events · {}",
            info.events,
            info.bundle_digest
        );
        if !info.telemetry_recomputed {
            outln!("    {side} · historical telemetry could not be reconstructed");
        }
    }
    match scope {
        index::ComparisonScope::SameHost => {
            outln!("    same-host · requires matching performance inventories")
        }
        index::ComparisonScope::CrossHost => {
            outln!("    cross-host · differences may include hardware and configuration");
            outln!(
                "    baseline inventory  {}",
                comparison.baseline.environment_digest
            );
            outln!(
                "    candidate inventory {}",
                comparison.candidate.environment_digest
            );
        }
    }
    outln!();
    for (side, run) in [
        ("baseline ", &comparison.baseline),
        ("candidate", &comparison.candidate),
    ] {
        outln!(
            "    {} {}  {}  {}  {:?}",
            style.dim(side),
            run.run_id,
            run.profile,
            run.scoring_model,
            run.result_state
        );
        outln!(
            "              {}",
            run.agent_build_hash
                .as_deref()
                .unwrap_or("executable hash unavailable")
        );
    }
    outln!();

    // Show the evidence decision before displaying either measurement.
    match comparison.comparability_status {
        index::ComparabilityStatus::Comparable => outln!(
            "  {} {}",
            style.green(&style.invert(" COMPARABLE ")),
            style.dim(match scope {
                index::ComparisonScope::SameHost =>
                    "matching inventory and signed workload conditions",
                index::ComparisonScope::CrossHost =>
                    "matching signed workload conditions across inventories",
            })
        ),
        index::ComparabilityStatus::Incomparable => {
            outln!(
                "  {} {}",
                style.yellow(&style.invert(" NOT COMPARABLE ")),
                style.dim("the differences below are not attributable to one cause")
            );
            for reason in &comparison.incomparable_reasons {
                outln!("    {} {reason}", style.yellow("·"));
            }
        }
        index::ComparabilityStatus::Unknown => {
            outln!(
                "  {} {}",
                style.yellow(&style.invert(" COMPARABILITY UNKNOWN ")),
                style.dim("the bundles do not contain enough signed evidence")
            );
        }
    }
    for reason in &comparison.comparability_unknown_reasons {
        outln!("    {} {reason}", style.yellow("·"));
    }

    if comparison.baseline.uncalibrated || comparison.candidate.uncalibrated {
        outln!(
            "  {}",
            style.yellow("Provisional scores. At least one result uses an uncalibrated model.")
        );
    }
    let loads = &comparison.web_latency;
    if loads.baseline.is_some()
        || loads.candidate.is_some()
        || comparison
            .metrics
            .iter()
            .any(index::MetricDelta::is_web_latency)
    {
        outln!();
        outln!("  Web latency · offered requests/s and successes per measured window");
        let rounded_tie = matches!((&loads.baseline, &loads.candidate),
            (Some(a), Some(b)) if a.offered_rate_per_s != b.offered_rate_per_s
                && format!("{:.2}", a.offered_rate_per_s) == format!("{:.2}", b.offered_rate_per_s));
        for (label, offer) in [
            ("baseline", &loads.baseline),
            ("candidate", &loads.candidate),
        ] {
            if let Some(load) = offer {
                let rate = if rounded_tie {
                    load.offered_rate_per_s.to_string()
                } else {
                    format!("{:.2}", load.offered_rate_per_s)
                };
                let successes = if load.successes_min == load.successes_max {
                    load.successes_min.to_string()
                } else {
                    format!("{}–{}", load.successes_min, load.successes_max)
                };
                outln!(
                    "    {label:<9} {rate} requests/s ({:.2}% of capacity) · {successes} successes",
                    100.0 * load.load_share,
                );
            } else {
                outln!("    {label:<9} unavailable");
            }
        }
        if !loads.same_offer() {
            outln!(
                "  {}",
                style.yellow(
                    "Web latency changes require matching offered rates and capacity shares."
                )
            );
        }
    }
    let total = |score: Option<f64>| {
        score
            .map(|value| format!("{value:.0}"))
            .unwrap_or_else(|| "n/a".into())
    };
    outln!();
    outln!(
        "  {} {}    {} {}",
        style.dim("baseline total"),
        total(comparison.baseline.total_score),
        style.dim("candidate total"),
        total(comparison.candidate.total_score)
    );

    outln!();

    // Column widths are measured from the rows about to be printed, not fixed.
    // A `{:<34}` name column does not truncate - it just stops padding - so a
    // metric whose key runs past the width pushed its own value columns right
    // and the table stopped being a table. `memory.bandwidth/latency_random.
    // single` is 38 characters and did exactly that.
    let rows: Vec<(String, String, String)> = comparison
        .metrics
        .iter()
        .map(|delta| {
            let [baseline, candidate] =
                darcbench_report::measurement::format_row([delta.baseline, delta.candidate]);
            (
                format!("{}/{}", delta.module, delta.metric_key),
                baseline,
                candidate,
            )
        })
        .collect();
    let width = |header: &str, pick: fn(&(String, String, String)) -> &String| {
        rows.iter()
            .map(|row| pick(row).chars().count())
            .chain(std::iter::once(header.chars().count()))
            .max()
            .unwrap_or(0)
    };
    let name_width = width("METRIC", |row| &row.0);
    let base_width = width("BASELINE", |row| &row.1);
    let cand_width = width("CANDIDATE", |row| &row.2);

    outln!(
        "  {}",
        style.dim(&format!(
            "{:<name_width$} {:>base_width$} {:>cand_width$} {:>10}  UNIT",
            "METRIC", "BASELINE", "CANDIDATE", "CHANGE"
        ))
    );

    for (delta, (name, baseline, candidate)) in comparison.metrics.iter().zip(&rows) {
        // Keep the raw values visible. Present a direction-adjusted change
        // only for comparable measurements. Colour conveys sign alone.
        let change = (delta.ratio - 1.0) * 100.0;
        let available = comparison.change_available(delta) && change.is_finite();
        let text = if available {
            format!("{change:+.1}%")
        } else {
            "n/a".to_owned()
        };
        let painted = if !available {
            style.dim(&text)
        } else if change > 0.05 {
            style.green(&text)
        } else if change < -0.05 {
            style.red(&text)
        } else {
            style.dim(&text)
        };

        // Right-aligned by hand: the painted string carries escape bytes that
        // `{:>10}` would count as visible width.
        let indent = " ".repeat(10usize.saturating_sub(text.chars().count()));
        outln!(
            "  {name:<name_width$} {baseline:>base_width$} {candidate:>cand_width$} \
             {indent}{painted}  {}",
            style.dim(&delta.unit),
        );
    }

    if !comparison.unmatched.is_empty() {
        outln!();
        outln!("  {}", heading(style, "NOT COMPARED"));
        for entry in &comparison.unmatched {
            outln!("    {} {}", style.dim("·"), style.dim(entry));
        }
    }
    outln!();
    Ok(0)
}

/// `darcbench prune`.
fn prune(
    cli: &Cli,
    style: &Style,
    state_dir: &std::path::Path,
    policy: crate::index::RetentionPolicy,
    confirm: bool,
) -> Result<i32> {
    if policy.is_empty() {
        noteln!(
            "{}",
            style.red(
                "no retention policy given. Pass --older-than-days and/or --keep-last; a prune \
                 with no policy deletes nothing rather than everything."
            )
        );
        return Ok(2);
    }
    if policy.selects_everything() {
        noteln!(
            "{}",
            style.red(
                "a policy of 0 selects every run. If that is really the intent, remove the runs \
                 directory deliberately; it is not something a mistyped flag should do."
            )
        );
        return Ok(2);
    }

    let _state = artifacts::state_lock(state_dir, false)?;
    let _operation = artifacts::operation_lock(state_dir)?;
    let (index, reconciled) = open_reconciled_index(style, state_dir);
    if confirm && !reconciled {
        // Refused rather than approximated. A `--keep-last` applied to a stale
        // index deletes by position in a list that does not describe the disk.
        noteln!(
            "{}",
            style.red(
                "refusing to delete: the index could not be brought up to date, so the policy \
                 would be applied to a list that may not describe what is on disk. Re-run once \
                 the agent holding the index has finished."
            )
        );
        return Ok(2);
    }
    let runs_dir = state_dir.join("runs");
    let outcome = index.prune(&runs_dir, policy, !confirm)?;
    report_prune(style, &outcome, confirm, cli.json, io::stdout().lock())
}

fn report_prune(
    style: &Style,
    outcome: &index::PruneOutcome,
    confirm: bool,
    json: bool,
    mut out: impl Write,
) -> Result<i32> {
    let exit = i32::from(!outcome.failed.is_empty());
    if json {
        serde_json::to_writer(
            &mut out,
            &serde_json::json!({
                "applied": confirm,
                "removed": outcome.removed,
                "retained_as_evidence": outcome.retained_as_evidence,
                "failed": outcome.failed.iter().map(|(run_id, error)| serde_json::json!({
                    "run_id": run_id, "error": error,
                })).collect::<Vec<_>>(),
                "bytes_freed": outcome.bytes_freed,
            }),
        )?;
        writeln!(out)?;
        return Ok(exit);
    }

    let verb = if confirm { "Removed" } else { "Would remove" };
    writeln!(
        out,
        "{} {} run(s), freeing {:.1} MiB.",
        verb,
        outcome.removed.len(),
        outcome.bytes_freed as f64 / (1024.0 * 1024.0),
    )?;
    for run_id in &outcome.removed {
        writeln!(out, "  {run_id}")?;
    }
    if !outcome.retained_as_evidence.is_empty() {
        writeln!(out, "\n{}", style.dim("Kept as evidence of invalid runs"))?;
        for run_id in &outcome.retained_as_evidence {
            writeln!(out, "  {run_id}")?;
        }
    }
    if !outcome.failed.is_empty() {
        noteln!(
            "{}",
            style.yellow(&format!(
                "Cleanup was incomplete for {} run(s).",
                outcome.failed.len()
            ))
        );
        for (run_id, error) in &outcome.failed {
            noteln!("  {run_id}  {error}");
        }
    }
    if !confirm && !outcome.removed.is_empty() {
        writeln!(out, "\n{}", style.dim("Re-run with --confirm to apply."))?;
    }
    Ok(exit)
}
fn report(
    cli: &Cli,
    state_dir: &std::path::Path,
    run_id: Option<String>,
    html: bool,
    diagnostics: bool,
) -> Result<i32> {
    let bundle = load_bundle(state_dir, run_id)?;
    if html {
        outln!("{}", darcbench_report::html::render_authenticated(&bundle));
    } else if diagnostics {
        let report = diagnostic_report(&bundle)?;
        cli::finish_output(write_json_line(io::stdout().lock(), &report, true));
    } else if bundle.has_private_diagnostic() {
        anyhow::bail!("the signed result may include private container output. Use --html or --diagnostics for a summary. Verify the original file locally.");
    } else if bundle.environment.has_private_mount_data() {
        anyhow::bail!("the signed legacy bundle includes private mount data or a hardware address. Use --html or --diagnostics for a redacted report. The original file is unchanged.");
    } else {
        cli::finish_output(write_json_line(io::stdout().lock(), &*bundle, !cli.json));
    }
    Ok(0)
}

fn diagnostic_report(bundle: &AuthenticatedBundle) -> Result<serde_json::Value> {
    let checked = bundle.verify_offline();
    checked
        .evidence
        .context("inconsistent measurement evidence")?;
    match checked.score_card {
        Some(Ok(())) => {}
        Some(Err(field)) => anyhow::bail!("inconsistent score card field {field}"),
        None => anyhow::bail!("unsupported source scoring model"),
    }
    // Interrupted runs can have useful verified observations. Preserve the
    // independent verdict next to them, including an Invalid outcome.
    Ok(serde_json::json!({
        "run_id": bundle.run.run_id,
        "bundle_digest": bundle.digest()?,
        "verdict": checked.verdict,
        "diagnostics": darcbench_report::performance_diagnostics(bundle),
    }))
}

fn load_bundle(state_dir: &std::path::Path, run_id: Option<String>) -> Result<AuthenticatedBundle> {
    let _state = artifacts::state_lock(state_dir, false)?;
    let _read = artifacts::archive_lock(state_dir)?;
    let runs_dir = state_dir.join("runs");
    if let Some(raw) = run_id {
        return Ok(artifacts::read_signed_bundle(&runs_dir, &raw.parse()?)?);
    }

    latest_bundle(&runs_dir)
}

// Caller holds the state lock for the entire search.
fn latest_bundle(runs_dir: &std::path::Path) -> Result<AuthenticatedBundle> {
    // Restoring or copying a run changes filesystem timestamps. The signed
    // finish time is independent of the cache and retains nanosecond precision.
    config::validate_directory(runs_dir, true)?;
    let mut newest: Option<AuthenticatedBundle> = None;
    for entry in std::fs::read_dir(runs_dir)? {
        let Ok(id) = entry?
            .file_name()
            .to_string_lossy()
            .parse::<darcbench_protocol::RunId>()
        else {
            continue;
        };
        let Ok(bundle) = artifacts::read_signed_bundle(runs_dir, &id) else {
            noteln!("warning: skipping unreadable or unverified run {id}");
            continue;
        };
        if bundle.run.state == RunState::Completed
            && newest.as_ref().is_none_or(|previous| {
                bundle.run.finished_at > previous.run.finished_at
                    || (bundle.run.finished_at == previous.run.finished_at
                        && id < previous.run.run_id)
            })
        {
            newest = Some(bundle);
        }
    }
    newest.context("no signed completed runs found")
}

fn verify(
    cli: &Cli,
    style: &Style,
    path: &std::path::Path,
    events: Option<&std::path::Path>,
    require_complete: bool,
) -> Result<i32> {
    anyhow::ensure!(
        !require_complete || events.is_some(),
        "--require-complete requires --events"
    );
    let file = std::fs::File::open(path)
        .with_context(|| format!("could not read {}", cli::path_label(path)))?;
    let bundle = darcbench_report::Bundle::from_json_file(file)
        .with_context(|| format!("{} is not a valid bundle", cli::path_label(path)))?;

    let (outcome, log) = if let Some(events) = events {
        let file = std::fs::File::open(events)
            .with_context(|| format!("could not read {}", cli::path_label(events)))?;
        let (outcome, log) =
            darcbench_report::event_log::verify_recording(&bundle, std::io::BufReader::new(file));
        (outcome, Some(log))
    } else {
        (verify_offline(&bundle), None)
    };
    let signature_ok = outcome.signature_valid == Some(true);
    let verified = signature_ok
        && log.as_ref().is_none_or(Result::is_ok)
        && outcome.verdict.state != darcbench_protocol::ResultState::Invalid;
    // Never report a completion policy result from an invalid recording.
    let completion =
        (require_complete && verified).then(|| strict::check_recording(&bundle, &outcome));
    let producer = bundle
        .meta
        .reported_executable_hash()
        .filter(|_| signature_ok);
    let evidence = match outcome.evidence {
        Ok(counts) => {
            let mut fields = serde_json::to_value(counts)?;
            fields["consistent"] = true.into();
            fields
        }
        Err(error) => serde_json::json!({"consistent": false, "first_mismatch": error.to_string()}),
    };

    if cli.json {
        let mut report = serde_json::json!({
            "path": artifacts::json_path(path),
            "signature_valid": signature_ok,
            "agent_build_hash": producer,
            "evidence": evidence,
            "event_log": log.as_ref().map(|result| match result {
                Ok(log) => serde_json::json!({
                    "consistent": true,
                    "events": log.events,
                    "signed_prefix": bundle.run.event_count,
                    "telemetry_recomputed": log.telemetry_recomputed,
                    "telemetry_ticks": bundle.telemetry.samples,
                    "agent_rss": bundle.telemetry.agent_rss.filter(|_| log.telemetry_recomputed),
                    "agent_rss_by_cycle": log.agent_rss_by_cycle,
                    "interrupted_streams": log.interrupted_streams,
                }),
                Err(error) => serde_json::json!({"consistent": false, "error": error.to_string()}),
            }),
            "scores_recomputed_match": outcome.recomputation_matched,
            "score_mismatch_field": outcome.mismatch_field,
            "score_card_matched": outcome.score_card.map(|card| card.is_ok()),
            "score_card_mismatch_field": outcome.score_card.and_then(Result::err),
            "verdict": outcome.verdict,
            "digest": match &log {
                Some(Ok(checked)) => Some(checked.bundle_digest.clone()),
                _ => bundle.digest().ok(),
            },
        });
        if require_complete {
            report["completion"] = match completion {
                Some(result) => {
                    serde_json::json!({"passed": result.is_ok(), "failure": result.err()})
                }
                None => serde_json::Value::Null,
            };
        }
        outln!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        outln!(
            "{}",
            style.bold(&format!("Verifying {}", cli::path_label(path)))
        );
        outln!(
            "  signature        {}",
            if signature_ok {
                style.green("valid")
            } else {
                style.red("INVALID")
            }
        );
        outln!(
            "  signed agent     {}",
            producer.unwrap_or("hash unavailable")
        );
        outln!(
            "  score recompute  {}",
            match outcome.score_card {
                Some(Ok(())) => style.green("matches reported metrics"),
                Some(Err(field)) => style.red(&format!("MISMATCH in score card field `{field}`")),
                None => style.red("IMPOSSIBLE - this build cannot recompute that scoring model"),
            }
        );
        match outcome.evidence {
            Ok(counts) => {
                outln!(
                    "  evidence         {} sampled metrics, {} summary only",
                    counts.sampled_metrics,
                    counts.summary_only_metrics
                );
                outln!(
                    "  module attempts  {} contracts checked, {} unknown, {} incomplete, {} unattempted",
                    counts.contract_checked_modules, counts.unknown_contract_modules,
                    counts.incomplete_modules, counts.unattempted_modules
                );
                outln!(
                    "  comparison       {} results lack verified facts, {} modules changed across cycles",
                    counts.missing_comparability_records, counts.changed_comparability_modules
                );
                if counts.cpu_allocation_gaps > 0 {
                    outln!(
                        "  CPU allocation   quota, affinity or worker count unavailable, comparisons uncertain"
                    );
                }
                if counts.system_inventory_gaps > 0 {
                    outln!(
                        "  inventory        {} other system fields unavailable for comparison",
                        counts.system_inventory_gaps
                    );
                }
                if counts.empty_web_capacity_windows > 0 {
                    outln!(
                        "  web              {} measured capacity windows with no requests dispatched",
                        counts.empty_web_capacity_windows
                    );
                }
                if counts.unresolved_web_latencies > 0 {
                    outln!(
                        "  web              {} latency series with zero timings despite successful responses",
                        counts.unresolved_web_latencies
                    );
                }
                if counts.unresolved_network_paths > 0 {
                    outln!(
                        "  network          {} series mix responding endpoints or IP families",
                        counts.unresolved_network_paths
                    );
                }
                if counts.unresolved_cache_latencies > 0 {
                    outln!(
                        "  cache            {} Valkey PING metrics reported as zero at the client timer resolution",
                        counts.unresolved_cache_latencies
                    );
                }
                if counts.unresolved_storage_targets > 0 {
                    outln!(
                        "  storage          {} results without a verified scratch device, comparisons uncertain",
                        counts.unresolved_storage_targets
                    );
                }
                if counts.undersampled_storage_tails > 0 {
                    outln!(
                        "  storage          {} QD1 p99 series withheld below 100 operations per repetition",
                        counts.undersampled_storage_tails
                    );
                }
                if counts.unresolved_storage_tails > 0 {
                    outln!(
                        "  storage          {} QD1 p99 series below timer resolution",
                        counts.unresolved_storage_tails
                    );
                }
            }
            Err(error) => outln!("  evidence         {}", style.red(&error.to_string())),
        }
        if let Some(log) = &log {
            match log {
                Ok(verified) => {
                    outln!(
                        "  event log        {} signed events and 2 notifications checked, {}",
                        bundle.run.event_count,
                        if verified.telemetry_recomputed {
                            "telemetry recomputed"
                        } else {
                            "legacy telemetry count checked"
                        }
                    );
                    if !verified.interrupted_streams.is_empty() {
                        outln!(
                            "  interrupted      {} sample streams, excluded from scoring (see --json)",
                            verified.interrupted_streams.len()
                        );
                    }
                    if let Some(rss) = bundle
                        .telemetry
                        .agent_rss
                        .filter(|_| verified.telemetry_recomputed)
                    {
                        outln!(
                            "  agent RSS        {} to {} observed ({}/{} ticks)",
                            human_bytes(rss.min_bytes),
                            human_bytes(rss.max_bytes),
                            rss.samples,
                            bundle.telemetry.samples
                        );
                        if !verified.agent_rss_by_cycle.is_empty() {
                            outln!(
                                "                   {} cycle windows available with --json",
                                verified.agent_rss_by_cycle.len()
                            );
                        }
                    }
                }
                Err(error) => outln!("  event log        {}", style.red(&error.to_string())),
            }
        }
        outln!("  verdict          {:?}", outcome.verdict.state);
        for reason in &outcome.verdict.reasons {
            outln!("    - {reason:?}");
        }
        if require_complete {
            match completion {
                None => outln!("  completion       unchecked (verification failed)"),
                Some(Ok(())) => outln!("  completion       all selected work completed"),
                Some(Err(reason)) => outln!("  completion       {reason}"),
            }
        }
    }

    Ok(if !verified {
        3
    } else if matches!(completion, Some(Err(_))) {
        4
    } else {
        0
    })
}

fn uninstall(cli: &Cli, style: &Style, state_dir: &std::path::Path, confirm: bool) -> Result<i32> {
    let removed = artifacts::uninstall(state_dir, confirm)
        .with_context(|| format!("could not safely uninstall {}", cli::path_label(state_dir)))?;
    let note = "Uninstall removes verified local state only. Review proxy status and roll back any managed proxy first.";
    if cli.json {
        outln!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "would_remove": [state_dir],
                "removed": removed,
                "note": note,
            }))?
        );
    } else {
        outln!("{}", style.bold("DARCBench uninstall"));
        outln!("  {note}");
        outln!("  {}", cli::path_label(state_dir));
        if removed {
            outln!("  {}", style.green("Removed."));
        } else if !state_dir.try_exists()? {
            outln!("  No local state found.");
        } else {
            outln!(
                "  {}",
                style.yellow("Nothing removed. Re-run with --confirm to delete.")
            );
        }
    }
    Ok(0)
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn json_line_matches_both_formats_and_preserves_write_and_flush_failures() {
        let value = serde_json::json!({"data":"ñ\n".repeat(32_768),"completed":true});
        struct Broken {
            on_write: bool,
        }
        impl std::io::Write for Broken {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.on_write {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(bytes.len())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        for (pretty, mut expected) in [
            (false, serde_json::to_vec(&value).unwrap()),
            (true, serde_json::to_vec_pretty(&value).unwrap()),
        ] {
            let mut bytes = Vec::new();
            write_json_line(&mut bytes, &value, pretty).unwrap();
            expected.push(b'\n');
            assert_eq!(bytes, expected);
            for on_write in [false, true] {
                assert_eq!(
                    write_json_line(Broken { on_write }, &value, pretty)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::BrokenPipe
                );
            }
        }
    }

    #[test]
    fn the_ignored_signal_mask_is_read_from_the_right_line() {
        let status = "Name:\tdarcbench\nSigBlk:\t0000000000000001\n\
                      SigIgn:\t0000000000001000\nSigCgt:\t0000000000000001\n";
        assert_eq!(ignored_signals(status), Some(0x1000));
        let nohup = "SigIgn:\t0000000000001001\n";
        assert_eq!(ignored_signals(nohup).map(|mask| mask & 1), Some(1));
        assert_eq!(ignored_signals("Name:\tx\n"), None);
        assert_eq!(ignored_signals("SigIgn:\tzz\n"), None);
    }

    #[test]
    fn diagnostics_check_the_source_and_retain_an_interrupted_verdict() {
        let original: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let key = AgentKey::generate().unwrap();
        assert!(
            diagnostic_report(&AuthenticatedBundle::try_from(original.clone()).unwrap()).is_ok()
        );
        let mut b = original.clone();
        b.run.state = RunState::Cancelled;
        assert!(AuthenticatedBundle::try_from(b.clone()).is_err());
        b.sign(&key).unwrap();
        let report = diagnostic_report(&AuthenticatedBundle::try_from(b).unwrap()).unwrap();
        assert_eq!(report["verdict"]["state"], "invalid");
        assert!(report["diagnostics"]["cycles"].is_array());
        for change in ["telemetry", "score", "unknown"] {
            let mut b = original.clone();
            match change {
                "telemetry" => b.telemetry.cpu_samples = Some(b.telemetry.samples + 1),
                "score" => b.scores.total = Some(123_456.0),
                _ => b.scores.scoring_model = "dbs/unknown".into(),
            }
            b.sign(&key).unwrap();
            assert!(
                diagnostic_report(&AuthenticatedBundle::try_from(b).unwrap()).is_err(),
                "{change}"
            );
        }
    }

    #[test]
    fn report_uses_signed_completion_order_and_preserves_explicit_interrupted_runs() {
        use darcbench_protocol::RunId;
        use std::fs;

        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        config::prepare_state_dir(&root).unwrap();
        let key = AgentKey::load_or_create(&root.join("agent.key")).unwrap();
        config::mark_state_dir(&root).unwrap();
        config::create_private_directory(&root.join("runs")).unwrap();
        let save = |i, state, at: &str, modified, invalid| {
            let mut b: darcbench_report::Bundle = serde_json::from_str(include_str!(
                "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
            ))
            .unwrap();
            let id = format!("run_{i:032x}");
            b.run.run_id = id.parse().unwrap();
            b.run.state = state;
            b.run.finished_at = at.parse().unwrap();
            b.sign(&key).unwrap();
            if invalid {
                b.run.duration_ms += 1;
            }
            let dir = root.join("runs").join(&id);
            config::create_private_directory(&dir).unwrap();
            let path = dir.join("bundle.json");
            artifacts::write_new(&path, &serde_json::to_vec(&b).unwrap()).unwrap();
            fs::File::open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified))
                .unwrap();
            id
        };
        let interrupted = save(3, RunState::Cancelled, "2026-12-16T00:00:00Z", 1000, false);
        assert!(load_bundle(&root, None).is_err());
        assert_eq!(
            load_bundle(&root, Some(interrupted)).unwrap().run.state,
            RunState::Cancelled
        );
        let winner = save(
            1,
            RunState::Completed,
            "2026-12-15T00:00:00.001Z",
            10,
            false,
        );
        save(
            2,
            RunState::Completed,
            "2026-12-15T00:00:00.001Z",
            700,
            false,
        );
        save(4, RunState::Completed, "2026-12-15T00:00:00Z", 900, false);
        let bad = save(5, RunState::Completed, "2026-12-17T00:00:00Z", 1100, true);
        assert!(load_bundle(&root, Some(bad)).is_err());
        assert_eq!(
            load_bundle(&root, None).unwrap().run.run_id.as_str(),
            winner
        );
        let even_later = save(
            6,
            RunState::Completed,
            "2026-12-15T00:00:00.001000001Z",
            5,
            false,
        );
        assert_eq!(
            load_bundle(&root, None).unwrap().run.run_id.as_str(),
            even_later
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_late_export_failure_preserves_the_json_or_plain_terminal_result() {
        let bundle: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        config::create_private_directory(&root).unwrap();
        for json in [false, true] {
            let path = root.join(format!("extra-{json}.json"));
            let export = artifacts::Export::plan(&root.join("state"), &path).unwrap();
            std::fs::write(&path, b"occupied").unwrap();
            let mut out = Vec::new();
            let err = emit_run(
                &mut out,
                &bundle,
                Some(export),
                json,
                &Style::new(false),
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("--output"));
            assert_eq!(std::fs::read(&path).unwrap(), b"occupied");
            if json {
                let mut expected = Vec::new();
                write_json_line(&mut expected, &bundle, false).unwrap();
                assert_eq!(out, expected);
            } else {
                let text = String::from_utf8(out).unwrap();
                assert!(text.contains(bundle.run.run_id.as_str()));
                assert!(!text.contains("Artifacts:"));
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn run_output_keeps_the_reason_but_suppresses_unusable_scores() {
        let mut bundle: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let render = |bundle: &darcbench_report::Bundle| {
            let mut out = Vec::new();
            write_run_outcome(&mut out, bundle).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(render(&bundle).contains("Provisional scores"));
        bundle.run.stopped_because = Some("Failed to save.\n\x1b[2J".into());
        for state in [RunState::Cancelled, RunState::Failed, RunState::Completed] {
            bundle.run.state = state;
            if state == RunState::Completed {
                bundle.verdict.state = darcbench_protocol::ResultState::Invalid;
            }
            let text = render(&bundle);
            assert!(text.contains("Failed to save.  [2J"));
            assert!(text.contains("Scores withheld"));
            assert!(!text.contains("total ") && !text.contains("Provisional"));
        }
    }

    #[test]
    fn terminal_summary_keeps_grade_coverage_and_stability_evidence_separate() {
        let bundle: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let render = |scores: &darcbench_scoring::ScoreCard| {
            let mut bytes = Vec::new();
            write_score_summary(&mut bytes, scores).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        let measured = render(&bundle.scores);
        assert!(measured.contains("dbs/0.1.0-dev is uncalibrated"));
        assert!(measured.contains("Standard categories 5/5"));
        assert!(measured.contains("nominal 8% · mean weight 9.52%"));
        assert!(measured.contains("median CV 0.41% · factor ×0.9979"));
        let mut empty = darcbench_scoring::ScoringModel::current()
            .score_run(darcbench_protocol::Profile::Custom, &[]);
        let text = render(&empty);
        assert!(text.contains("No stability estimate"));
        assert!(text.contains("Insufficient evidence to score WordPress Hosting"));
        assert!(!text.contains("Next.js"));
        assert!(!measured.contains("Insufficient evidence to score"));
        assert!(text.contains("total        n/a"));
        assert!(!text.contains("factor"));
        empty.total = Some(400.0);
        empty.uncapped_total = Some(950.0);
        empty.weak_link_applied = true;
        let fallback = render(&empty);
        assert!(fallback.contains("default factor ×0.9500"));
        assert!(fallback.contains("950.00  weak-link cap applied"));
    }

    #[test]
    fn wrapping_keeps_every_line_inside_the_column() {
        let text = "This run will write about 5 GiB in total. On flash storage that is \
                    endurance spent permanently, and on a consumer SSD a run like this is a \
                    measurable fraction of a day's normal writes.";
        let indent = 33;
        let lines = wrap_indented(text, 100, indent);
        assert!(lines.len() > 1, "a paragraph must actually wrap");
        for line in &lines {
            assert!(
                line.chars().count() + indent <= 100,
                "line overruns the terminal: {line:?}"
            );
        }
    }

    #[test]
    fn wrapping_loses_no_words() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        let joined = wrap_indented(text, 40, 20).join(" ");
        assert_eq!(joined, text);
    }

    /// A path or identifier wider than the column is emitted whole. Splitting
    /// it would produce something that cannot be copied out of the terminal.
    #[test]
    fn an_overlong_word_is_not_broken() {
        let path = "/very/long/path/that/exceeds/the/available/width/by/a/lot";
        let lines = wrap_indented(&format!("see {path} now"), 40, 20);
        assert!(
            lines.iter().any(|line| line.contains(path)),
            "the path must survive intact: {lines:?}"
        );
    }

    #[test]
    fn wrapping_an_empty_message_produces_nothing_to_print() {
        assert!(wrap_indented("", 80, 10).is_empty());
    }

    /// A narrow terminal must still make progress rather than emit one word
    /// per line forever or divide by zero on the available width.
    #[test]
    fn wrapping_survives_an_indent_wider_than_the_terminal() {
        let lines = wrap_indented("alpha beta gamma", 20, 40);
        assert!(!lines.is_empty());
        assert_eq!(lines.join(" "), "alpha beta gamma");
    }
}
