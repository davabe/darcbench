//! Command-line interface.
//!
//! Commands support `--json` for machine consumption and `--no-color`
//! for logs and CI. Human output is decorated; JSON output is never decorated,
//! never interleaved with progress text, and is a single well-formed document
//! on stdout so `darcbench run --json | jq` works.

use clap::{Parser, Subcommand};

use crate::config::DEFAULT_PORT;

/// Preserve readable paths as-is. Escape raw bytes and terminal controls
/// instead of losing the distinction between two different filenames.
pub(crate) fn path_label(path: &std::path::Path) -> String {
    match path.to_str() {
        Some(text) if !text.chars().any(char::is_control) => text.to_owned(),
        _ => format!("{path:?}"),
    }
}

/// Print a line of a command's answer.
///
/// `println!` panics once the reader has gone, and a release build turns that
/// into an abort with a core dump, for something as ordinary as `| head`.
/// There is nobody left to answer, so stop quietly with a failure status.
macro_rules! outln {
    () => {
        $crate::cli::print_line(format_args!(""))
    };
    ($($line:tt)+) => {
        $crate::cli::print_line(format_args!($($line)+))
    };
}
pub(crate) use outln;

/// Print a line beside a command's answer, on stderr.
///
/// `eprintln!` panics too when the terminal has gone. What these lines
/// accompany is already done or still under way, so losing one changes
/// nothing.
macro_rules! noteln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}
pub(crate) use noteln;

pub(crate) fn print_line(line: std::fmt::Arguments<'_>) {
    use std::io::Write;
    finish_output(writeln!(std::io::stdout(), "{line}"));
}

/// Use the same exit status and quiet pipe handling for streamed reports.
pub(crate) fn finish_output(result: std::io::Result<()>) {
    use std::io::Write;
    if let Err(error) = result {
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            let _ = writeln!(std::io::stderr(), "darcbench: could not print: {error}");
        }
        std::process::exit(1);
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "darcbench",
    version,
    about = "DARC//BENCH - Deployment, Application, Runtime & Compute benchmark suite",
    long_about = "DARCBench measures real server and web-application performance.\n\
                  Tombatossals Softworks LLC - https://darcbench.com"
)]
pub(crate) struct Cli {
    /// Emit machine-readable JSON instead of formatted text.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Disable ANSI colour. Also honoured via the NO_COLOR environment variable.
    // NO_COLOR=1 is a common setting. Clap's bool parser rejects it before
    // dispatching any command, so use the non-empty value as the default.
    #[arg(long, global = true, default_value_t = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()))]
    pub(crate) no_color: bool,

    /// Never prompt; fail instead of asking. Implied by --json.
    #[arg(long, global = true)]
    pub(crate) non_interactive: bool,

    /// Do not draw the live dashboard during a run; print plain progress lines
    /// instead. The dashboard is already off when output is redirected, under
    /// --json, and under --no-color; this is for a terminal that could show it
    /// but should not spend anything on it.
    // Same trap as NO_COLOR above: `=1` must not break every command.
    #[arg(
        long,
        global = true,
        env = "DARCBENCH_NO_TUI",
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    pub(crate) no_tui: bool,

    /// Override the state directory (agent key, run artifacts).
    /// DARCBENCH_HOME sets it too.
    // Read in `config::default_state_dir`, where an empty value means unset.
    // Clap would reject it before dispatching any command.
    #[arg(long, global = true, value_hint = clap::ValueHint::DirPath)]
    pub(crate) home: Option<std::path::PathBuf>,

    /// Log verbosity: error, warn, info, debug, trace.
    #[arg(long, global = true, env = "DARCBENCH_LOG", default_value = "warn")]
    pub(crate) log: String,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// The reverse-proxy actions, in the order an operator should use them.
#[derive(Debug, Subcommand)]
pub(crate) enum ProxyCommand {
    /// Print the configuration that would be written. Writes nothing.
    ///
    /// Always run this first. It is the whole file, so you can read it, and it
    /// is the same bytes `apply` writes.
    Preview {
        /// nginx or apache.
        #[arg(long, default_value = "nginx")]
        server: String,

        /// Port the agent is listening on.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,

        /// URL prefix the dashboard will answer on.
        #[arg(long, default_value = "/darcbench/")]
        location: String,
    },

    /// Write the configuration and have the web server validate it.
    ///
    /// Stops there. It does not reload your server, because a written file
    /// changes nothing until the server re-reads it and that moment is yours
    /// to choose. If the server's own validator rejects the configuration, the
    /// file is removed and anything it displaced is put back before the error
    /// is printed.
    Apply {
        #[arg(long, default_value = "nginx")]
        server: String,

        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,

        #[arg(long, default_value = "/darcbench/")]
        location: String,

        /// Required. Without it this reports what it would do and exits.
        #[arg(long)]
        confirm: bool,
    },

    /// Remove the configuration DARCBench wrote, and restore what it displaced.
    ///
    /// Removes only what the receipt in the state directory records creating.
    /// A rollback that guessed would eventually delete a file somebody else
    /// put there.
    Rollback {
        /// Required. Without it this reports what it would remove and exits.
        #[arg(long)]
        confirm: bool,

        /// Remove the file even though something still includes it. Your
        /// server will fail to start at the next reload until you remove that
        /// line too.
        #[arg(long)]
        force: bool,
    },

    /// Ask the web server whether its live configuration is valid.
    ///
    /// Run this after adding the `include` line. `apply` can only prove the
    /// snippet parses on its own; this proves it parses where you put it.
    Verify {
        #[arg(long, default_value = "nginx")]
        server: String,
    },

    /// Check the staged snippet and backup against their receipt. Use verify for live syntax.
    Status,
}

/// Accept a checksum from sha256sum or a digest copied from bundle metadata.
fn expected_agent_sha256(value: &str) -> Result<String, &'static str> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("expected 64 lowercase hexadecimal digits with an optional sha256: prefix");
    }
    Ok(format!("sha256:{hex}"))
}

/// The same workload arguments are accepted by the planner and the executor.
#[derive(Debug, clap::Args)]
pub(crate) struct PlanArgs {
    /// quick, standard, standard-local, deep, endurance, read-only, web or custom.
    /// standard-local uses Standard sampling without external transfers.
    #[arg(long, default_value = "quick")]
    pub(crate) profile: crate::runner::PlanProfile,

    /// Explicit module list. The result is classified as custom.
    #[arg(long, value_delimiter = ',')]
    pub(crate) modules: Option<Vec<darcbench_protocol::ModuleId>>,

    /// Endurance cycle target in minutes. A duration override is custom.
    #[arg(long)]
    pub(crate) duration_minutes: Option<u32>,

    /// Require this executable's SHA-256 before planning or starting work.
    /// Use 64 lowercase hexadecimal digits, optionally prefixed with sha256:.
    /// An unreadable or different executable stops even a forced run.
    #[arg(long, value_name = "DIGEST", value_parser = expected_agent_sha256, value_hint = clap::ValueHint::Other)]
    pub(crate) expect_agent_sha256: Option<String>,

    /// Require an isolated host without TCP listeners (including SSH),
    /// database installations or production signals. Probe selected local
    /// interpreters and container images. Fail if any module is degraded
    /// or incomplete. The --force flag cannot bypass these requirements.
    #[arg(long)]
    pub(crate) require_all: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Write a shell completion script to stdout. No files are installed.
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Opt in to a private history service over a local Unix socket.
    #[command(subcommand)]
    Connect(crate::connected::Action),

    /// Check the proposed run and its resource costs without starting it.
    Doctor(PlanArgs),

    /// Print the system inventory without running anything.
    Inspect {
        /// Include identifying fields (hostname, MAC addresses). Local only.
        #[arg(long)]
        include_sensitive: bool,
    },

    /// Serve the local dashboard and wait for a browser to drive it.
    Serve {
        /// Port to bind. Never 80, 443 or another well-known service port.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,

        /// Address to bind. Defaults to loopback; anything else is opt-in and
        /// warned about loudly.
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,

        /// Reuse a fixed access token instead of generating one per start.
        /// Supply at least 32 printable ASCII bytes without surrounding
        /// whitespace. Startup output omits configured credentials.
        #[arg(long, env = "DARCBENCH_TOKEN", hide_env_values = true, value_hint = clap::ValueHint::Other)]
        token: Option<String>,

        /// Read one fixed bearer of up to 4096 bytes from a private
        /// regular file owned by the service user.
        #[arg(long, conflicts_with = "token")]
        token_file: Option<std::path::PathBuf>,
    },

    /// Run a benchmark to completion on the command line.
    Run {
        #[command(flatten)]
        plan: PlanArgs,

        /// Proceed despite non-blocking preflight warnings.
        #[arg(long)]
        force: bool,

        /// Write an additional bundle to a new file in an existing directory
        /// outside the managed agent state. Existing paths are refused.
        /// A late export error returns 1 and keeps the primary output on stdout.
        #[arg(long)]
        output: Option<std::path::PathBuf>,

        /// Let this Linux user inspect or cancel this CLI run from another
        /// terminal with the same state directory. Off by default.
        #[arg(long)]
        local_control: bool,
    },

    /// Host a benchmark origin for a load generator on another machine, and
    /// wait for its report.
    ///
    /// This is the machine being measured. It starts an HTTP origin on the
    /// interface you name, prints one ticket, and waits. Nothing is served to
    /// anyone who does not present the ticket's token, so the ticket is a
    /// secret: carry it to the generator machine over a channel you trust.
    ///
    /// It exists because a load generator sharing a machine with the server it
    /// is loading competes with it for CPU, which puts a floor under every
    /// latency figure `web.static` reports. See docs/ROADMAP.md, Phase 3.
    WebTarget {
        /// Address to listen on. Must be one of this host's own interfaces,
        /// and never a wildcard: 0.0.0.0 would expose the origin on networks
        /// you were not thinking about.
        #[arg(long)]
        bind: String,

        /// Terminate TLS, with a certificate generated for this session and
        /// carried in the ticket. Recommended on any network you do not own.
        #[arg(long)]
        tls: bool,

        /// Minutes to wait for the generator before giving up.
        #[arg(long, default_value_t = 10)]
        minutes: u64,
    },

    /// Generate load against a DARCBench target on another machine.
    ///
    /// Requires live consent from the target. A session can request up to
    /// 512 MiB of object bodies, including warm-ups. Headers, TLS records
    /// and retransmissions add traffic. Use only on authorised networks.
    WebDrive {
        /// Pass "-" to read one private ticket from stdin. Direct values
        /// appear in process listings and shell history.
        #[arg(long, env = "DARCBENCH_TICKET", hide_env_values = true, value_hint = clap::ValueHint::Other)]
        ticket: String,

        /// Limit the run to requests.small_keepalive, connections.per_request,
        /// throughput.medium or throughput.large. The default runs all four.
        #[arg(long)]
        shape: Option<String>,

        /// Requests per second to offer. The target may clamp it, and every
        /// clamp is reported rather than applied silently.
        #[arg(long, default_value_t = 32.0)]
        rate: f64,

        /// Seconds to hold each shape.
        #[arg(long, default_value_t = 10)]
        seconds: u64,

        /// Concurrent connections.
        #[arg(long, default_value_t = 32)]
        connections: u32,
    },

    /// Generate, preview, install or roll back a reverse-proxy configuration
    /// for the dashboard.
    ///
    /// This is the only part of DARCBench that writes to your web server's
    /// configuration, and it is deliberately narrow: it adds one file whose
    /// name and directory are fixed at compile time, it never edits a file you
    /// wrote, and it never reloads your server. Removing the file it adds
    /// returns the server to exactly its previous behaviour.
    ///
    /// Refused outright on Plesk, cPanel and other panels that generate the
    /// web server's configuration themselves. Use the panel's own
    /// reverse-proxy feature there.
    #[command(subcommand)]
    Proxy(ProxyCommand),

    /// Show the most recent runs.
    Status {
        /// How many runs to list.
        #[arg(long, default_value_t = 20, conflicts_with = "live")]
        limit: usize,

        /// Read the current CLI run started with --local-control.
        #[arg(long)]
        live: bool,
    },

    /// Request cancellation of one CLI run started with --local-control.
    /// Always use the full ID from status --live. A stopped run is invalid.
    Cancel { run_id: darcbench_protocol::RunId },

    /// Compare two runs metric by metric.
    ///
    /// Ratios account for metric direction. Interpret a change only when
    /// change_available is true. Web latency also requires matching offers.
    Compare {
        /// Baseline run ID, or its directory with --recordings.
        baseline: std::path::PathBuf,
        /// Candidate run ID, or its directory with --recordings.
        candidate: std::path::PathBuf,
        /// Verify bundle.json and events.ndjson in each directory without opening local history.
        #[arg(long)]
        recordings: bool,
        /// Cross-host allows inventory differences. Other evidence checks still apply.
        #[arg(long, value_enum, default_value = "same-host")]
        scope: crate::index::ComparisonScope,
    },

    /// Apply a retention policy to the stored runs.
    ///
    /// Deleting a benchmark result is not undoable and the bundle is the only
    /// copy, so this reports what it would remove unless `--confirm` is given,
    /// and it never removes an `Invalid` run: the reason a run failed is
    /// evidence.
    Prune {
        /// Remove runs that finished more than this many days ago.
        #[arg(long)]
        older_than_days: Option<u32>,

        /// Keep only this many runs, newest first.
        #[arg(long)]
        keep_last: Option<usize>,

        /// Actually delete. Without this, the command only reports.
        #[arg(long)]
        confirm: bool,
    },

    /// Read a saved result, summary, score breakdown, print sheet, repetitions, timeline or HTML.
    Report {
        /// Run id. Defaults to the most recent completed run.
        run_id: Option<String>,

        /// Emit the HTML report instead of the JSON bundle.
        #[arg(long)]
        html: bool,

        /// Print derived performance diagnostics as JSON, separate from the signed bundle.
        #[arg(long, conflicts_with = "html")]
        diagnostics: bool,

        /// Check the recording and display a compact terminal report. Requires events.ndjson.
        #[arg(long, conflicts_with_all = ["html", "diagnostics", "json"])]
        summary: bool,

        /// Reproduce a completed score from its recording. Add --json for exact ratios.
        #[arg(long, conflicts_with_all = ["summary", "html", "diagnostics", "timeline", "samples"])]
        score: bool,

        /// Emit a printable HTML score sheet after checking the bundle and events.ndjson.
        #[arg(long, conflicts_with_all = ["summary", "score", "html", "diagnostics", "timeline", "samples", "cycle", "json"])]
        sheet: bool,

        /// Check the full recording and show time windows. Add --json for all ranges.
        #[arg(long, conflicts_with_all = ["summary", "html", "diagnostics"])]
        timeline: bool,

        /// Group consecutive residual CPU readings strictly above PCT (0 to 100).
        /// Requires --timeline. Display only. Shows the first 256 groups.
        #[arg(long, requires = "timeline", value_name = "PCT", conflicts_with_all = ["summary", "html", "diagnostics", "score", "sheet", "samples", "cycle"])]
        external_above: Option<darcbench_report::event_log::ExternalThreshold>,

        /// Check the recording and inspect one metric, e.g. cpu.mixed/integer_sort.multi.
        /// Add --json for exact values. Requires events.ndjson.
        #[arg(long, value_name = "MODULE/METRIC", conflicts_with_all = ["summary", "html", "diagnostics", "timeline"])]
        samples: Option<crate::samples::Selection>,

        /// Select a zero-based cycle for --samples. Defaults to cycle 0.
        // Clap can waive a requirement if another flag excludes the
        // required argument. Never accept a silently ignored cycle.
        #[arg(long, requires = "samples", conflicts_with_all = ["summary", "score", "html", "diagnostics", "timeline"])]
        cycle: Option<u32>,
    },

    /// Verify a stored bundle's signature and revalidate it.
    Verify {
        /// Path to a bundle.json.
        path: std::path::PathBuf,

        /// Also check a local events.ndjson against the signed bundle.
        #[arg(long)]
        events: Option<std::path::PathBuf>,

        /// Require every selected module and metric in every cycle, without
        /// degradation or early stop. Exit 4 for a verified recording that
        /// fails this policy. Requires --events. Does not check host isolation.
        #[arg(long, requires = "events")]
        require_complete: bool,
    },

    /// Describe what an uninstall would remove, and optionally do it.
    Uninstall {
        /// Actually delete. Without this, the command only reports.
        #[arg(long)]
        confirm: bool,
    },
}

/// Minimal ANSI helper. Colour is opt-out, and never emitted when stdout is
/// not a terminal or when `--json` is in effect.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Style {
    enabled: bool,
}

impl Style {
    pub(crate) fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Whether output is being decorated at all.
    ///
    /// This is the single signal for "stdout is an interactive terminal that
    /// wants escape sequences", so the live dashboard keys off the same fact
    /// as colour rather than re-deriving it and drifting from it.
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn dim(&self, text: &str) -> String {
        self.wrap("\x1b[2m", text)
    }
    pub(crate) fn bold(&self, text: &str) -> String {
        self.wrap("\x1b[1m", text)
    }
    pub(crate) fn cyan(&self, text: &str) -> String {
        self.wrap("\x1b[36m", text)
    }
    pub(crate) fn green(&self, text: &str) -> String {
        self.wrap("\x1b[32m", text)
    }
    pub(crate) fn yellow(&self, text: &str) -> String {
        self.wrap("\x1b[33m", text)
    }
    pub(crate) fn red(&self, text: &str) -> String {
        self.wrap("\x1b[31m", text)
    }
    pub(crate) fn magenta(&self, text: &str) -> String {
        self.wrap("\x1b[35m", text)
    }

    /// Reverse video, for a badge that has to be found at a glance.
    ///
    /// Used only for a run's final verdict. It is deliberately rare: a screen
    /// where several things are shouting has nothing that stands out.
    pub(crate) fn invert(&self, text: &str) -> String {
        self.wrap("\x1b[7m", text)
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("{code}{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

/// Pads an already-decorated string to `width` display columns.
///
/// `plain` is the same text without escape sequences, and it is what the width
/// is measured against. This exists because `format!("{:<12}", decorated)`
/// counts the escape bytes as characters: a red twelve-character cell carries
/// nine invisible bytes, `format!` believes it is already over width, adds no
/// padding at all, and every column to its right drifts left by a different
/// amount on every row. The columns only stay aligned if the padding is
/// computed from the text a person can actually see.
///
/// Character count rather than byte length, so a `·` or a box-drawing glyph is
/// one column and not two or three.
pub(crate) fn pad(decorated: &str, plain: &str, width: usize) -> String {
    let visible = plain.chars().count();
    format!("{decorated}{}", " ".repeat(width.saturating_sub(visible)))
}

impl Cli {
    // Clap propagates global options given before the subcommand after it
    // has checked the subcommand's own conflicts. Cover both argument orders.
    pub(crate) fn checked_output(self) -> Result<Self, clap::Error> {
        use clap::CommandFactory;
        if self.json {
            let mode = match self.command {
                Some(Command::Report { summary: true, .. }) => "--summary",
                Some(Command::Report { sheet: true, .. }) => "--sheet",
                _ => return Ok(self),
            };
            return Err(Self::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("{mode} cannot be used with --json"),
            ));
        }
        Ok(self)
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn live_state_is_explicit_and_only_an_exact_id_can_request_a_stop() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("darcbench").chain(args.iter().copied()))
        };
        assert!(matches!(
            parse(&["run"]).unwrap().command,
            Some(Command::Run {
                local_control: false,
                ..
            })
        ));
        assert!(matches!(
            parse(&["run", "--local-control", "--json"])
                .unwrap()
                .command,
            Some(Command::Run {
                local_control: true,
                ..
            })
        ));
        assert!(matches!(
            parse(&["status", "--live"]).unwrap().command,
            Some(Command::Status { live: true, .. })
        ));
        assert!(parse(&["status", "--live", "--limit", "1"]).is_err());
        assert!(parse(&["cancel"]).is_err());
        for id in [
            "latest",
            "..",
            "run_123",
            "run_FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
        ] {
            assert!(parse(&["cancel", id]).is_err());
        }
        assert!(parse(&["cancel", "run_00000000000000000000000000000000"]).is_ok());
    }

    #[test]
    fn repetition_selection_is_exact_and_exclusive() {
        let choice = "cpu.mixed/integer_sort.multi";
        for args in [
            vec!["report", "--samples", choice],
            vec![
                "report",
                "run",
                "--samples",
                choice,
                "--cycle",
                "19",
                "--json",
            ],
            vec!["--json", "report", "--samples", choice],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("darcbench").chain(args))
                .and_then(Cli::checked_output)
                .unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Report {
                    samples: Some(_),
                    ..
                })
            ));
        }
        for invalid in [
            "",
            "/metric",
            "cpu.mixed/",
            "cpu.mixed",
            "bad id/x",
            "a/b/c",
            "a/..",
            "a/abc\n",
            "a/\u{1b}[4m",
            "a/k*=x",
        ] {
            assert!(Cli::try_parse_from(["darcbench", "report", "--samples", invalid]).is_err());
        }
        for other in [
            "--timeline",
            "--summary",
            "--diagnostics",
            "--html",
            "--score",
        ] {
            assert!(
                Cli::try_parse_from(["darcbench", "report", other, "--samples", choice]).is_err()
            );
        }
        assert!(Cli::try_parse_from(["darcbench", "report", "--cycle", "9"]).is_err());
        for mode in [
            "--score",
            "--summary",
            "--timeline",
            "--diagnostics",
            "--html",
        ] {
            let error =
                Cli::try_parse_from(["darcbench", "report", "--cycle", "9", mode]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        for i in ["-1", "4294967296", "3.5"] {
            assert!(Cli::try_parse_from([
                "darcbench",
                "report",
                "--samples",
                choice,
                "--cycle",
                i
            ])
            .is_err());
        }
    }

    #[test]
    fn printable_sheet_is_a_standalone_output() {
        for args in [
            vec!["report", "--sheet"],
            vec!["report", "my-run", "--sheet"],
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("darcbench").chain(args))
                .and_then(Cli::checked_output)
                .unwrap();
            assert!(matches!(
                parsed.command,
                Some(Command::Report { sheet: true, .. })
            ));
        }
        for args in [
            vec!["--json", "report", "--sheet"],
            vec!["report", "--sheet", "--json"],
            vec!["report", "--sheet", "--summary"],
            vec!["report", "--score", "--sheet"],
            vec!["report", "--sheet", "--html"],
            vec!["report", "--sheet", "--diagnostics"],
            vec!["report", "--timeline", "--sheet"],
            vec![
                "report",
                "--sheet",
                "--samples",
                "cpu.mixed/crypto_sha256.single",
            ],
            vec!["report", "--cycle", "0", "--sheet"],
        ] {
            let err = Cli::try_parse_from(std::iter::once("darcbench").chain(args))
                .and_then(Cli::checked_output)
                .unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn score_has_its_own_terminal_and_json_modes() {
        for args in [
            vec!["report", "--score"],
            vec!["report", "my-run", "--score", "--json"],
            vec!["--json", "report", "--score"],
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("darcbench").chain(args.clone()))
                .and_then(Cli::checked_output)
                .unwrap();
            assert_eq!(parsed.json, args.contains(&"--json"));
            assert!(matches!(
                parsed.command,
                Some(Command::Report { score: true, .. })
            ));
        }
        for flag in ["--summary", "--html", "--diagnostics", "--timeline"] {
            let error = Cli::try_parse_from(["darcbench", "report", "--score", flag]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        assert!(Cli::try_parse_from(["darcbench", "report", "--score", "--cycle", "1"]).is_err());
    }

    #[test]
    fn timeline_has_its_own_terminal_and_json_modes() {
        for args in [
            vec!["report", "--timeline"],
            vec!["report", "my-run", "--timeline", "--json"],
            vec!["--json", "report", "--timeline"],
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("darcbench").chain(args.clone()))
                .and_then(Cli::checked_output)
                .unwrap();
            assert_eq!(parsed.json, args.contains(&"--json"));
            assert!(matches!(
                parsed.command,
                Some(Command::Report { timeline: true, .. })
            ));
        }
        for flag in ["--summary", "--html", "--diagnostics"] {
            let error =
                Cli::try_parse_from(["darcbench", "report", "--timeline", flag]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn an_external_cpu_filter_belongs_only_to_the_timeline() {
        for flags in [
            vec!["report", "--timeline", "--external-above", "0"],
            vec![
                "report",
                "saved",
                "--external-above=4.1",
                "--timeline",
                "--json",
            ],
            vec!["--json", "report", "--timeline", "--external-above", "100"],
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("darcbench").chain(flags))
                .and_then(Cli::checked_output)
                .unwrap();
            assert!(matches!(
                parsed.command,
                Some(Command::Report {
                    timeline: true,
                    external_above: Some(_),
                    ..
                })
            ));
        }
        for flags in [
            vec!["--external-above=1"],
            vec!["--external-above=1", "--summary"],
            vec!["--external-above=1", "--html"],
            vec!["--external-above=1", "--diagnostics"],
            vec!["--external-above=1", "--score"],
            vec!["--external-above=1", "--sheet"],
            vec!["--external-above=1", "--cycle", "1"],
            vec!["--external-above=1", "--timeline", "--summary"],
            vec![
                "--external-above=1",
                "--samples",
                "cpu.mixed/integer_sort.multi",
            ],
            vec!["--timeline", "--external-above=-1"],
            vec!["--timeline", "--external-above=NaN"],
            vec!["--timeline", "--external-above=100.01"],
            vec!["--timeline", "--external-above=1", "--external-above=2"],
            vec!["--timeline", "--external-above"],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["darcbench", "report"]
                        .into_iter()
                        .chain(flags.iter().copied())
                )
                .is_err(),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn a_report_summary_has_one_output_mode() {
        for args in [
            vec!["report", "--summary"],
            vec!["report", "my-run", "--summary"],
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("darcbench").chain(args))
                .and_then(Cli::checked_output)
                .unwrap();
            assert!(matches!(
                parsed.command,
                Some(Command::Report { summary: true, .. })
            ));
        }
        for args in [
            ["report", "--summary", "--json"],
            ["--json", "report", "--summary"],
            ["report", "--diagnostics", "--summary"],
            ["report", "--summary", "--html"],
        ] {
            let error = Cli::try_parse_from(std::iter::once("darcbench").chain(args))
                .and_then(Cli::checked_output)
                .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn default_invocation_has_no_subcommand() {
        let cli = Cli::parse_from(["darcbench"]);
        assert!(cli.command.is_none());
        assert!(!cli.json);
    }

    #[test]
    fn serve_defaults_to_loopback_and_the_default_port() {
        let cli = Cli::parse_from(["darcbench", "serve"]);
        match cli.command {
            Some(Command::Serve {
                port,
                bind,
                token,
                token_file,
            }) => {
                assert_eq!(port, DEFAULT_PORT);
                assert_eq!(bind, "127.0.0.1");
                assert!(token.is_none());
                assert!(token_file.is_none());
            }
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn supplying_both_bearer_sources_never_echoes_the_credential() {
        let secret = "a".repeat(64);
        let error = Cli::try_parse_from([
            "darcbench",
            "serve",
            "--token",
            &secret,
            "--token-file",
            "credential",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(!error.to_string().contains(&secret));
    }

    #[test]
    fn a_pinned_plan_checks_the_running_agent_before_loading_modules() {
        let actual = darcbench_report::BundleMeta::new(crate::AGENT_VERSION)
            .agent_build_hash
            .unwrap();
        let raw = actual.strip_prefix("sha256:").unwrap();
        for action in ["doctor", "run"] {
            let parse = |digest: &str| {
                Cli::try_parse_from(["darcbench", action, "--expect-agent-sha256", digest])
            };
            for bad in [
                "",
                "sha256:",
                &raw[..63],
                &"A".repeat(64),
                &format!("{raw}0"),
                &format!("sha256:{actual}"),
                &format!("{raw}\n"),
            ] {
                assert!(parse(bad).is_err(), "{bad:?}");
            }
            let plan = |digest: &str| {
                let args = match parse(digest).unwrap().command {
                    Some(Command::Doctor(args) | Command::Run { plan: args, .. }) => args,
                    _ => unreachable!(),
                };
                crate::runner::RunPlan::from_cli(args)
            };
            assert!(plan(raw).is_ok());
            assert!(plan(&actual).is_ok());
            assert!(matches!(
                plan(&"0".repeat(64)),
                Err(crate::runner::RunError::InvalidPlan {
                    code: "agent.executable",
                    ..
                })
            ));
        }
    }

    #[test]
    fn run_accepts_a_comma_separated_module_list() {
        let cli = Cli::parse_from([
            "darcbench",
            "run",
            "--modules",
            "cpu.mixed,memory.bandwidth",
        ]);
        match cli.command {
            Some(Command::Run { plan, .. }) => {
                assert_eq!(
                    plan.modules
                        .unwrap()
                        .iter()
                        .map(|id| id.as_str())
                        .collect::<Vec<_>>(),
                    ["cpu.mixed", "memory.bandwidth"]
                );
                assert_eq!(
                    plan.profile,
                    crate::runner::PlanProfile::Builtin(darcbench_protocol::Profile::Quick)
                );
            }
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn doctor_parses_the_same_endurance_plan_as_run_without_an_override() {
        let args = [
            "--profile",
            "endurance",
            "--duration-minutes",
            "2",
            "--modules",
            "cpu.mixed",
        ];
        let parse =
            |command| Cli::try_parse_from(["darcbench", command].into_iter().chain(args)).unwrap();
        let Some(Command::Doctor(preview)) = parse("doctor").command else {
            panic!("expected doctor")
        };
        let Some(Command::Run { plan, .. }) = parse("run").command else {
            panic!("expected run")
        };
        assert_eq!(preview.profile, plan.profile);
        assert_eq!(preview.modules, plan.modules);
        assert_eq!(preview.duration_minutes, plan.duration_minutes);
        assert!(Cli::try_parse_from(["darcbench", "doctor", "--force"]).is_err());
        assert!(Cli::try_parse_from(["darcbench", "report", "--diagnostics", "--html"]).is_err());
    }

    #[test]
    fn comparison_directories_are_explicit_and_keep_non_unicode_paths() {
        use crate::index::ComparisonScope;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(b"second-\xfe".to_vec());
        for recordings in [false, true] {
            let args = ["darcbench", "compare", "first"]
                .map(OsString::from)
                .into_iter()
                .chain([path.clone()])
                .chain(recordings.then(|| OsString::from("--recordings")));
            let Some(Command::Compare {
                baseline,
                candidate,
                scope,
                recordings: supplied,
            }) = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("expected compare")
            };
            assert_eq!(supplied, recordings);
            assert_eq!(baseline, std::path::Path::new("first"));
            assert_eq!(candidate.as_os_str(), path);
            assert_eq!(scope, ComparisonScope::SameHost);
        }
    }

    #[test]
    fn completion_policy_is_explicit_and_requires_a_recording() {
        let start = ["darcbench", "verify", "bundle.json"];
        assert!(Cli::try_parse_from(start.into_iter().chain(["--require-complete"])).is_err());
        for expected in [false, true] {
            let args = start
                .into_iter()
                .chain(["--events", "events.ndjson", "--json"])
                .chain(expected.then_some("--require-complete"));
            let Some(Command::Verify {
                require_complete, ..
            }) = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("expected verification");
            };
            assert_eq!(require_complete, expected);
        }
        for cmd in ["doctor", "run", "report"] {
            assert!(Cli::try_parse_from(["darcbench", cmd, "--require-complete"]).is_err());
        }
    }

    #[test]
    fn require_all_is_opt_in_for_the_two_plan_commands() {
        for command in ["doctor", "run"] {
            for expected in [false, true] {
                let args = ["darcbench", command]
                    .into_iter()
                    .chain(expected.then_some("--require-all"));
                let plan = match Cli::try_parse_from(args).unwrap().command {
                    Some(Command::Doctor(args) | Command::Run { plan: args, .. }) => args,
                    _ => panic!("expected a plan"),
                };
                assert_eq!(
                    crate::runner::RunPlan::from_cli(plan)
                        .unwrap()
                        .require_all(),
                    expected
                );
            }
        }
        assert!(Cli::try_parse_from(["darcbench", "serve", "--require-all"]).is_err());
    }

    #[test]
    fn global_flags_work_after_the_subcommand() {
        let cli = Cli::parse_from(["darcbench", "run", "--json", "--no-color"]);
        assert!(cli.json);
        assert!(cli.no_color);
    }

    #[test]
    fn uninstall_requires_explicit_confirmation() {
        let cli = Cli::parse_from(["darcbench", "uninstall"]);
        match cli.command {
            Some(Command::Uninstall { confirm }) => assert!(!confirm),
            other => panic!("expected uninstall, got {other:?}"),
        }
    }

    /// The bug this guards: `format!("{:<12}", coloured)` counts escape bytes
    /// as visible characters, so a coloured cell gets no padding at all and
    /// every column to its right drifts.
    #[test]
    fn padding_is_measured_on_the_visible_text_not_the_escape_bytes() {
        let style = Style::new(true);
        let coloured = style.red("Invalid");
        assert!(
            coloured.len() > "Invalid".len(),
            "precondition: escapes exist"
        );

        let padded = pad(&coloured, "Invalid", 12);
        assert!(padded.starts_with(&coloured));
        assert_eq!(
            padded.len() - coloured.len(),
            5,
            "12 columns minus 7 visible characters is 5 spaces"
        );
    }

    #[test]
    fn padding_never_truncates_text_wider_than_its_column() {
        let padded = pad("SelfReported", "SelfReported", 4);
        assert_eq!(padded, "SelfReported", "a column may be overrun, never cut");
    }

    /// Multi-byte characters are one column each, not one per byte.
    #[test]
    fn padding_counts_characters_rather_than_bytes() {
        let padded = pad("·····", "·····", 7);
        assert_eq!(padded.chars().count(), 7);
    }

    #[test]
    fn style_is_a_no_op_when_disabled() {
        let plain = Style::new(false);
        assert_eq!(plain.cyan("hello"), "hello");
        assert_eq!(plain.bold("x"), "x");

        let coloured = Style::new(true);
        assert!(coloured.cyan("hello").contains("\x1b[36m"));
        assert!(coloured.cyan("hello").ends_with("\x1b[0m"));
    }
}
