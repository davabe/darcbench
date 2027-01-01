//! Runs the portable measurement engine and prints every repetition it took.
//!
//! # What this is for
//!
//! Before a machine can anchor a scoring model it has to be characterised, and
//! for the client line that includes characterising it *under each operating
//! system it will be compared across*
//! ([ADR-0016](../../../docs/adr/0016-client-reference-darc-ref-c1.md)). Nothing
//! in this workspace could do that: `darcbench-agent` is the server line and is
//! Linux-only by design, and `darcbench-core` is a library with no entry point.
//! So the cross-OS delta that ADR-0016 promises to disclose was not measurable
//! by anyone, including its author.
//!
//! This is the missing instrument. It runs `cpu.mixed` and `memory.bandwidth`
//! through the real [`BenchmarkModule`] path - the same calibration, the same
//! repetition loop, the same statistics the product publishes - and writes one
//! CSV row per repetition.
//!
//! # What this is not
//!
//! **It never produces a score.** No reference profile is consulted, no
//! normalisation happens, and no bundle is written or signed. The output is raw
//! measurements in physical units, which is the only thing that can honestly be
//! compared across two operating systems before anyone knows what the delta is.
//! Scoring a machine against an anchor calibrated on the other OS is the
//! question this instrument exists to make answerable, not one it may assume.
//!
//! # Identical inputs on purpose
//!
//! Ordinary suite runs leave `MachineFacts` at its default on every platform.
//! That is deliberate. Fact discovery is `/proc` and `/sys` on Linux and would
//! have to be WMI on Windows, so populating it would feed the two runs
//! *different* inputs and quietly fold the difference between two inventory
//! implementations into a number reported as a difference between two operating
//! systems. The modules document their fallbacks for absent facts and record
//! that they used them.
//!
//! The consequence, stated because it is a real limit: `memory.bandwidth` sizes
//! its working set from an assumed cache rather than the real one, so its
//! absolute figures are not comparable with a full agent run. Compare thread
//! counts and buffer sizes before interpreting any cross-OS delta.
//!
//! The optional Linux memory diagnostic isolates one kernel with a fixed
//! buffer size and seed. It checks effective memory before allocation and
//! retains the selected profile's calibration and sampling policy.
//!
//! # Usage
//!
//! ```text
//! darcbench-characterise [--profile quick|standard|deep] [--passes N] [--label TEXT]
//! ```
//!
//! CSV on stdout, one row per repetition. Provenance as NDJSON on stderr, one
//! object per module per pass, carrying the calibrated work sizes and the ISA
//! dispatch the run actually took. Redirect them separately:
//!
//! ```text
//! darcbench-characterise --label windows > windows.csv 2> windows.ndjson
//! ```
//!
//! See `docs/CHARACTERISATION-RUNBOOK.md` for the procedure the output is for.

use std::io::Write as _;
use std::process::ExitCode;

use darcbench_core::cpu_mixed::CpuMixed;
use darcbench_core::memory_bandwidth::{MemoryBandwidth, MemoryDiagnostic};
use darcbench_core::module::NullReporter;
use darcbench_core::{BenchmarkModule, ModuleError, ModuleManifest, ModuleParams};
use darcbench_protocol::metrics::Direction;
use darcbench_protocol::Profile;

/// The target triple, captured at build time by `build.rs`.
const TARGET: &str = env!("DARCBENCH_TARGET");

const USAGE: &str = "\
darcbench-characterise - raw cross-OS characterisation of the measurement engine

USAGE:
    darcbench-characterise [OPTIONS]

OPTIONS:
    --profile <quick|standard|deep>  Repetition counts and target duration [default: deep]
    --passes <N>                     Whole-suite repeats, 1..=20 [default: 3]
    --label <TEXT>                   Free text recorded in every row, e.g. the OS
    -h, --help                       Print this

LINUX MEMORY DIAGNOSTIC:
    --memory-metric <KEY>            One non-cache metric, e.g. random_read.single
                                     .single uses one thread, .multi uses two
    --memory-working-set-mib <M>     MiB per worker buffer, 1..=256 [default: 128]
    --memory-min-passes <N>          Floor after calibration, 1..=4 [default: 1]
    --memory-seed <U64>              Decimal permutation seed [default: corpus seed]
    --memory-persistent-workers      Keep two .multi workers from first touch to finish

LINUX CACHE DIAGNOSTIC:
    --cache-read-kib <K>             KiB per worker, 32..=2048 in multiples of 4
    --cache-workers <N>              1..=8 workers, both cache flags required
    Measures a fixed-size scan. Cache residency is unknown. Use on its own.

BOTH DIAGNOSTICS:
    One suite pass only. Cooperative time limit of 60 seconds. Working buffers
    may use up to 25% of effective available memory. No CPU suite is run.

OUTPUT:
    CSV on stdout, one row per repetition. NDJSON provenance on stderr.
    A failed memory diagnostic exits with an error. Completed observations
    appear only in the failed provenance record, never as a complete CSV run.
    Never a score: raw measurements in physical units only.
";

struct Options {
    profile: Profile,
    passes: u32,
    label: String,
    diagnostic: Option<MemoryDiagnostic>,
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(message) => {
            eprintln!("darcbench-characterise: {message}");
            ExitCode::FAILURE
        }
    }
}

fn provenance(options: &Options, pass: u32, manifest: &ModuleManifest) -> serde_json::Value {
    serde_json::json!({
        "label": options.label,
        "target": TARGET,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "profile": options.profile.as_str(),
        "pass": pass,
        "module": manifest.id.as_str(),
        "module_version": manifest.version,
    })
}

fn record_failure(
    record: &mut serde_json::Value,
    diagnostic: MemoryDiagnostic,
    error: ModuleError,
) {
    let (cause, mut context) = error.into_parts();
    context
        .entry("diagnostic")
        .or_insert_with(|| diagnostic.settings());
    record["context"] = context.into();
    record["status"] = "failed".into();
    record["error"] = cause.to_string().into();
}

fn run() -> Result<ExitCode, String> {
    let Some(options) = parse_args(std::env::args().skip(1))? else {
        print!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    let params = ModuleParams::for_profile(options.profile);
    let cpu_mixed = CpuMixed::new();
    let memory_bandwidth = MemoryBandwidth::new();
    let modules: &[&dyn BenchmarkModule] = if options.diagnostic.is_some() {
        &[&memory_bandwidth]
    } else {
        &[&cpu_mixed, &memory_bandwidth]
    };
    let reporter = NullReporter::default();

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    writeln!(
        out,
        "label,target,os,arch,profile,pass,module,module_version,metric,unit,direction,rep,warmup,\
         value,duration_ms"
    )
    .map_err(|error| format!("writing the header: {error}"))?;

    // Passes are whole-suite repeats, not extra repetitions. A cross-OS delta
    // means nothing without the within-OS spread to compare it against, and
    // raising `measured_reps` would not give that: it would widen one sample of
    // one machine state. Re-running the whole suite re-calibrates, re-warms and
    // re-schedules, which is the variation an operator actually sees.
    for pass in 1..=options.passes {
        for module in modules {
            let manifest = module.manifest();
            let id = manifest.id.as_str();
            let mut record = provenance(&options, pass, manifest);
            let output = match options.diagnostic {
                Some(diagnostic) => {
                    let result = effective_memory()
                        .map_err(ModuleError::Precondition)
                        .and_then(|bytes| {
                            memory_bandwidth.characterise(
                                options.profile,
                                diagnostic,
                                bytes,
                                &reporter,
                            )
                        });
                    match result {
                        Ok(output) => output,
                        Err(error) => {
                            record_failure(&mut record, diagnostic, error);
                            eprintln!("{record}");
                            return Ok(ExitCode::FAILURE);
                        }
                    }
                }
                None => module
                    .run(&params, &reporter)
                    .map_err(|error| format!("`{id}` failed on pass {pass}: {error}"))?,
            };
            for metric in &output.metrics {
                let direction = match metric.direction {
                    Direction::HigherIsBetter => "higher_is_better",
                    Direction::LowerIsBetter => "lower_is_better",
                };
                for sample in &metric.samples {
                    writeln!(
                        out,
                        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                        options.label,
                        TARGET,
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                        options.profile.as_str(),
                        pass,
                        id,
                        manifest.version,
                        metric.key,
                        metric.unit,
                        direction,
                        sample.rep,
                        sample.warmup,
                        sample.value,
                        sample.duration_ms,
                    )
                    .map_err(|error| format!("writing a sample: {error}"))?;
                }
            }

            record["warnings"] = serde_json::json!(output
                .warnings
                .iter()
                .map(|warning| &warning.message)
                .collect::<Vec<_>>());
            record["context"] = output.context.into();
            eprintln!("{record}");
        }
    }

    out.flush()
        .map_err(|error| format!("flushing stdout: {error}"))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "linux")]
fn effective_memory() -> Result<u64, String> {
    use darcbench_inventory::{memory::MemoryInfo, platform::Platform};
    let mut gaps = Vec::new();
    let platform = Platform::collect(&mut gaps);
    let memory = MemoryInfo::collect(&mut gaps);
    match platform.effective_available_memory(memory.checked_available_bytes()) {
        0 => Err("no verified memory headroom for the diagnostic".into()),
        bytes => Ok(bytes),
    }
}

#[cfg(not(target_os = "linux"))]
fn effective_memory() -> Result<u64, String> {
    Err("the bounded memory diagnostic needs Linux memory accounting".into())
}

/// Parses the argument list. Returns `Ok(None)` when help was requested.
fn parse_args(args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut profile = Profile::Deep;
    let mut passes = None;
    let mut metric = None;
    let mut working_set_mib = None;
    let mut cache_kib = None;
    let mut cache_workers = None;
    let mut min_passes = None;
    let mut persistent_workers = false;
    let mut seed = None;
    let mut label = String::from("unlabelled");
    let mut args = args;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--profile" => {
                let value = args.next().ok_or("`--profile` needs a value")?;
                profile = match value.as_str() {
                    "quick" => Profile::Quick,
                    "standard" => Profile::Standard,
                    "deep" => Profile::Deep,
                    // Only the three that mean something here. `endurance` is a
                    // duration-driven curve and `web_only` selects modules this
                    // binary does not have, so accepting either would produce a
                    // run that silently did not do what was asked.
                    other => {
                        return Err(format!(
                            "unknown profile `{other}`; expected quick, standard or deep"
                        ))
                    }
                };
            }
            "--passes" => {
                let value = args.next().ok_or("`--passes` needs a value")?;
                let count = value
                    .parse::<u32>()
                    .map_err(|_| format!("`--passes` wants a number, got `{value}`"))?;
                if !(1..=20).contains(&count) {
                    return Err(format!("`--passes` must be 1 to 20, got {count}"));
                }
                if passes.replace(count).is_some() {
                    return Err("duplicate `--passes`".into());
                }
            }
            "--memory-metric" => {
                let key = args.next().ok_or("`--memory-metric` needs a value")?;
                if metric.replace(key).is_some() {
                    return Err("only one memory metric is allowed".into());
                }
            }
            "--memory-persistent-workers" => {
                if persistent_workers {
                    return Err("duplicate `--memory-persistent-workers`".into());
                }
                persistent_workers = true;
            }
            "--memory-working-set-mib"
            | "--memory-min-passes"
            | "--memory-seed"
            | "--cache-read-kib"
            | "--cache-workers" => {
                let value = args
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(|| format!("`{arg}` needs an unsigned decimal integer"))?;
                let slot = match arg.as_str() {
                    "--memory-working-set-mib" => &mut working_set_mib,
                    "--memory-min-passes" => &mut min_passes,
                    "--cache-read-kib" => &mut cache_kib,
                    "--cache-workers" => &mut cache_workers,
                    _ => &mut seed,
                };
                if slot.replace(value).is_some() {
                    return Err(format!("duplicate `{arg}`"));
                }
            }
            "--label" => {
                let value = args.next().ok_or("`--label` needs a value")?;
                // Rejected rather than quoted: this binary writes CSV by hand,
                // and a label that needs escaping is a label that will be
                // mis-parsed by whatever reads it. Refusing is honest; emitting
                // a row nothing can parse is not.
                if value.contains([',', '"', '\n', '\r']) {
                    return Err("`--label` may not contain a comma, quote or newline".to_string());
                }
                label = value;
            }
            other => return Err(format!("unknown argument `{other}`; try --help")),
        }
    }

    let memory_options =
        working_set_mib.is_some() || min_passes.is_some() || seed.is_some() || persistent_workers;
    let diagnostic = if cache_kib.is_some() || cache_workers.is_some() {
        if metric.is_some() || memory_options {
            return Err("cache and memory diagnostic options cannot be combined".into());
        }
        let (Some(kib), Some(workers)) = (cache_kib, cache_workers) else {
            return Err("supply both `--cache-read-kib` and `--cache-workers`".into());
        };
        Some(MemoryDiagnostic::cache_read(kib, workers).map_err(|error| error.to_string())?)
    } else if let Some(metric) = metric {
        let plan = MemoryDiagnostic::new(
            &metric,
            working_set_mib.unwrap_or(128),
            min_passes.unwrap_or(1),
            seed,
        )
        .map_err(|error| error.to_string())?;
        Some(if persistent_workers {
            plan.with_persistent_workers()
                .map_err(|error| error.to_string())?
        } else {
            plan
        })
    } else {
        if memory_options {
            return Err("memory options require `--memory-metric`".into());
        }
        None
    };
    if diagnostic.is_some() && passes.is_some_and(|n| n != 1) {
        return Err("a memory diagnostic permits only one suite pass".into());
    }
    Ok(Some(Options {
        profile,
        passes: passes.unwrap_or(if diagnostic.is_some() { 1 } else { 3 }),
        label,
        diagnostic,
    }))
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Options>, String> {
        parse_args(args.iter().map(|arg| (*arg).to_string()))
    }

    #[test]
    fn failed_diagnostic_provenance_retains_evidence_and_escapes_errors() {
        let options = parse(&[
            "--profile",
            "quick",
            "--label",
            "deadline",
            "--memory-metric",
            "random_read.single",
            "--memory-working-set-mib",
            "64",
            "--memory-seed",
            "18446744073709551615",
        ])
        .unwrap()
        .unwrap();
        let module = MemoryBandwidth::new();
        for observed in [false, true] {
            let mut error = ModuleError::Workload("interrupted\nexample".into());
            if observed {
                error = error.with_evidence("diagnostic", serde_json::json!({
                    "completed_samples": [{"rep":0,"warmup":true,"value":20.1,"duration_ms":3000}],
                }));
            }
            let mut record = provenance(&options, 1, module.manifest());
            record_failure(&mut record, options.diagnostic.unwrap(), error);
            assert_eq!(record.to_string().lines().count(), 1);
            assert_eq!(record["label"], "deadline");
            assert_eq!(record["profile"], "quick");
            assert_eq!(record["module"], "memory.bandwidth");
            assert_eq!(record["module_version"], module.manifest().version);
            assert_eq!(record["status"], "failed");
            assert_eq!(record["error"], "workload failed: interrupted\nexample");
            let d = &record["context"]["diagnostic"];
            if observed {
                assert_eq!(d["completed_samples"][0]["value"], 20.1);
            } else {
                assert_eq!(d["metric"], "random_read.single");
                assert_eq!(d["working_set_bytes_per_worker"], 64 << 20);
                assert_eq!(d["seed"], "18446744073709551615");
                assert!(d.get("probes").is_none());
            }
        }
    }

    #[test]
    fn the_defaults_are_the_thorough_ones() {
        let options = parse(&[]).unwrap().unwrap();
        assert_eq!(options.profile.as_str(), "deep");
        assert_eq!(options.passes, 3, "one pass cannot show within-OS spread");
        assert_eq!(options.label, "unlabelled");
        assert!(options.diagnostic.is_none());
    }

    #[test]
    fn memory_options_isolate_one_metric_and_one_pass() {
        for key in ["random_read.single", "triad.multi", "latency_random.single"] {
            let options = parse(&[
                "--memory-metric",
                key,
                "--memory-working-set-mib",
                "180",
                "--memory-min-passes",
                "2",
                "--memory-seed",
                "18446744073709551615",
            ])
            .unwrap()
            .unwrap();
            assert_eq!(options.passes, 1);
            assert!(options.diagnostic.is_some());
        }
        assert!(parse(&["--memory-metric", "sequential_copy.multi", "--passes", "1"]).is_ok());
    }

    #[test]
    fn persistent_workers_require_a_bounded_pair() {
        let flag = "--memory-persistent-workers";
        assert!(parse(&[flag]).is_err());
        assert!(parse(&[flag, "--memory-metric", "triad.single"]).is_err());
        assert!(parse(&[flag, "--memory-metric", "triad.multi", flag]).is_err());
        assert!(parse(&[flag, "--memory-metric", "triad.multi"]).is_ok());
    }

    #[test]
    fn cache_diagnostics_require_an_explicit_size_and_worker_count() {
        for (size, workers, shape) in [("32", "1", "single"), ("2048", "8", "multi")] {
            let opts = parse(&["--cache-workers", workers, "--cache-read-kib", size])
                .unwrap()
                .unwrap();
            assert_eq!(opts.passes, 1);
            let settings = opts.diagnostic.unwrap().settings();
            assert_eq!(settings["metric"], format!("cache_read.{shape}"));
            assert_eq!(
                settings["working_set_bytes_per_worker"],
                size.parse::<u64>().unwrap() * 1024
            );
            assert_eq!(settings["threads"], workers.parse::<u64>().unwrap());
            assert_eq!(settings["persistent_workers"], false);
        }
        let scan = ["--cache-read-kib", "512", "--cache-workers", "8"];
        for edit in [
            &["--memory-metric", "triad.multi"][..],
            &["--memory-persistent-workers"],
            &["--memory-seed", "1"],
            &["--memory-min-passes", "1"],
            &["--memory-working-set-mib", "1"],
            &["--passes", "2"],
            &["--cache-workers", "8"],
            &["--cache-read-kib", "512"],
        ] {
            assert!(parse(&[&scan[..], edit].concat()).is_err(), "{edit:?}");
        }
        for args in [&scan[0..1], &scan[0..2], &scan[2..4], &scan[0..3]] {
            assert!(parse(args).is_err());
        }
        for (size, count) in [
            ("0", "2"),
            ("31", "2"),
            ("33", "2"),
            ("2049", "2"),
            ("18446744073709551615", "2"),
            ("512", "0"),
            ("512", "-2"),
            ("512", "9"),
            ("512", "x"),
        ] {
            assert!(parse(&["--cache-read-kib", size, "--cache-workers", count]).is_err());
        }
    }

    #[test]
    fn invalid_experiments_cannot_fall_through_to_the_suite() {
        for arg in [
            "--memory-seed",
            "--memory-working-set-mib",
            "--memory-min-passes",
        ] {
            assert!(parse(&[arg, "1"]).is_err());
            assert!(parse(&["--memory-metric", "triad.single", arg]).is_err());
            assert!(parse(&["--memory-metric", "triad.single", arg, "-1"]).is_err());
            assert!(parse(&["--memory-metric", "triad.single", arg, "1", arg, "1"]).is_err());
        }
        for (arg, value) in [
            ("--passes", "2"),
            ("--memory-metric", "random_read.multi"),
            ("--memory-seed", "18446744073709551616"),
            ("--memory-working-set-mib", "0"),
            ("--memory-working-set-mib", "257"),
            ("--memory-min-passes", "0"),
            ("--memory-min-passes", "5"),
        ] {
            assert!(parse(&["--memory-metric", "random_read.single", arg, value]).is_err());
        }
        for invalid in [
            "",
            "random_read",
            "random_read.multi.extra",
            "latency_random.multi",
            "cache_read.single",
            "unknown.single",
        ] {
            assert!(parse(&["--memory-metric", invalid]).is_err());
        }
    }

    #[test]
    fn a_profile_this_binary_cannot_honour_is_refused() {
        // `endurance` is a duration-driven curve and `web_only` selects modules
        // that are not here. Accepting either would run something other than
        // what was asked, quietly.
        for profile in ["endurance", "web_only", "read_only", "custom", "nonsense"] {
            assert!(
                parse(&["--profile", profile]).is_err(),
                "`{profile}` must be refused rather than silently substituted"
            );
        }
        for profile in ["quick", "standard", "deep"] {
            assert!(parse(&["--profile", profile]).is_ok(), "{profile}");
        }
    }

    #[test]
    fn a_label_that_would_break_the_csv_is_refused_not_quoted() {
        for bad in ["a,b", "a\"b", "a\nb"] {
            assert!(
                parse(&["--label", bad]).is_err(),
                "{bad:?} would produce a row nothing can parse"
            );
        }
        assert_eq!(
            parse(&["--label", "windows-11-msvc"])
                .unwrap()
                .unwrap()
                .label,
            "windows-11-msvc"
        );
    }

    #[test]
    fn the_pass_count_is_bounded_at_both_ends() {
        assert!(
            parse(&["--passes", "0"]).is_err(),
            "zero passes measures nothing"
        );
        assert!(
            parse(&["--passes", "21"]).is_err(),
            "an unbounded run is not a characterisation"
        );
        assert!(parse(&["--passes", "x"]).is_err());
        assert_eq!(parse(&["--passes", "20"]).unwrap().unwrap().passes, 20);
    }

    #[test]
    fn a_flag_missing_its_value_fails_rather_than_defaulting() {
        for flag in ["--profile", "--passes", "--label"] {
            assert!(
                parse(&[flag]).is_err(),
                "{flag} consumed nothing and continued"
            );
        }
    }

    #[test]
    fn help_is_not_a_run() {
        assert!(parse(&["--help"]).unwrap().is_none());
        assert!(parse(&["-h"]).unwrap().is_none());
    }

    #[test]
    fn an_unknown_argument_is_refused() {
        assert!(
            parse(&["--score"]).is_err(),
            "this binary has no scoring surface"
        );
    }

    /// The target triple must be real, because comparing two CSVs that both say
    /// `unknown` compares nothing.
    #[test]
    fn the_build_target_was_captured() {
        assert_ne!(TARGET, "unknown", "build.rs did not see cargo's TARGET");
        assert!(TARGET.contains('-'), "not a target triple: {TARGET}");
    }
}
