//! Offline batch entry point. One input yields one NDJSON record, including
//! failures, so bad evidence cannot silently disappear from a corpus.

use darcbench_rescore as job;

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use darcbench_report::Bundle;
use darcbench_scoring::{ScoringModel, SCORING_MODEL_VERSION};
use job::{Rejection, Rescored};
use serde::Serialize;

#[derive(Parser)]
#[command(
    version,
    about = "Verify signed bundles and rescore them offline. Writes NDJSON to stdout."
)]
struct Args {
    /// Exact target model. The source model always comes from the signed bundle.
    #[arg(long, default_value = SCORING_MODEL_VERSION)]
    model: String,
    /// Render an interactive offline snapshot of up to 50 inputs on stdout.
    #[arg(long)]
    html: bool,
    /// Local bundle files, processed in argument order.
    #[arg(required = true)]
    bundles: Vec<PathBuf>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Record<'a> {
    Rescored {
        input: usize,
        #[serde(flatten)]
        result: &'a Rescored,
    },
    Rejected {
        input: usize,
        error: &'a Rejection,
    },
}

// An offline working-set limit, independent of any future HTTP upload policy.
// Limit the actual read as well, even if a file grows after the metadata check.
const MAX_BYTES: u64 = darcbench_report::transfer::MAX_RESCORE_BYTES;

fn read_bundle(path: &Path) -> Result<Bundle, Rejection> {
    let meta = path.metadata().map_err(|_| Rejection::Unreadable)?;
    if !meta.is_file() {
        return Err(Rejection::Unreadable);
    }
    if meta.len() > MAX_BYTES {
        return Err(Rejection::TooLarge);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| Rejection::Unreadable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Rejection::TooLarge);
    }
    serde_json::from_slice(&bytes).map_err(|_| Rejection::Malformed)
}

fn main() -> io::Result<ExitCode> {
    let args = Args::parse();
    let Some(model) = ScoringModel::for_version(&args.model) else {
        eprintln!("unsupported target model: {}", args.model);
        return Ok(ExitCode::from(2));
    };
    if args.html && args.bundles.len() > 50 {
        eprintln!("HTML snapshots support up to 50 inputs");
        return Ok(ExitCode::from(2));
    }
    let mut rows = Vec::new();
    let mut out = io::stdout().lock();
    let mut exit = ExitCode::SUCCESS;
    // Use the input ordinal for diagnostics. A file name may disclose a home
    // directory, and an invalid bundle cannot establish its own identity.
    for (index, path) in args.bundles.iter().enumerate() {
        let input = index + 1;
        let job = read_bundle(path).and_then(|bundle| job::rescore(bundle, &model));
        let record = match &job {
            Ok(result) => Record::Rescored { input, result },
            Err(error) => {
                exit = ExitCode::from(3);
                Record::Rejected { input, error }
            }
        };
        if args.html {
            rows.push(match &job {
                Ok(card) => serde_json::json!({"input":input,"result":card}),
                Err(error) => serde_json::json!({"input":input,"status":"rejected","error":error}),
            });
            continue;
        }
        serde_json::to_writer(&mut out, &record)?;
        out.write_all(b"\n")?;
    }
    if args.html {
        out.write_all(job::snapshot(&rows).as_bytes())?;
    }
    out.flush()?;
    Ok(exit)
}
