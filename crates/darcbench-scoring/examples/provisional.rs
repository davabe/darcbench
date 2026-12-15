//! Offline cost of producing every provisional score in one ordered run.
//! No workload execution. Validate any original evidence separately first.
use darcbench_protocol::{metrics::ModuleStatus, ModuleResult, Profile};
use darcbench_scoring::{ProvisionalScores, ScoringModel};
use serde::Deserialize;
use std::{env, error::Error, fs::File, io, time::Instant};

#[derive(Deserialize)]
struct Input {
    run: Run,
    scores: Scores,
    modules: Vec<ModuleResult>,
}

#[derive(Deserialize)]
struct Run {
    profile: Profile,
}

#[derive(Deserialize)]
struct Scores {
    scoring_model: String,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let path = args.next().ok_or("expected a bundle file")?;
    let incremental = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("full") => false,
        Some("incremental") => true,
        _ => return Err("expected full or incremental".into()),
    };
    let input: Input = serde_json::from_reader(io::BufReader::new(File::open(path)?))?;
    let model = ScoringModel::for_version(&input.scores.scoring_model).ok_or("unknown model")?;
    let mut events = Vec::with_capacity(input.modules.len());
    let start = Instant::now();
    let mut live = ProvisionalScores::default();
    for (i, module) in input.modules.iter().enumerate() {
        if matches!(
            module.status,
            ModuleStatus::Completed | ModuleStatus::Degraded
        ) {
            let prefix = &input.modules[..=i];
            let score = if incremental {
                live.event(&model, input.run.profile, prefix)
                    .ok_or("invalid sequence")?
            } else {
                model.score_run(input.run.profile, prefix).to_event(true)
            };
            events.push(score);
        }
    }
    let elapsed = start.elapsed();
    if events.is_empty() {
        return Err("no completed attempts".into());
    }
    eprintln!("{} {}", events.len(), elapsed.as_nanos());
    serde_json::to_writer(io::stdout().lock(), &events)?;
    Ok(())
}
