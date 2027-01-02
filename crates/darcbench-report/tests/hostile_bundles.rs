//! One hostile edit at a time against real signed results.
//!
//! The verifier reads files that strangers wrote. Every leaf and container of
//! the signed corpus is replaced, dropped or repeated here, then judged twice:
//! as an edited file, and re-signed by an attacker with their own key. The
//! first must fail its signature. The second must never crash a reader, reach
//! a rankable tier or keep a score its measurements do not reproduce.
//!
//! The default run samples the edits. Set `DARCBENCH_HOSTILE_STRIDE=1` to
//! try all of them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

use darcbench_report::{html, performance_diagnostics, validate_bundle, AgentKey, Bundle};
use serde_json::{json, Value};

const DEFAULT_STRIDE: usize = 97;

#[derive(Clone, Debug)]
enum Step {
    Key(String),
    Index(usize),
}

#[derive(Clone, Debug)]
enum Edit {
    Replace(Value),
    Remove,
    Repeat,
}

fn paths(value: &Value, here: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    if !here.is_empty() {
        out.push(here.clone());
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                here.push(Step::Key(key.clone()));
                paths(child, here, out);
                here.pop();
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                here.push(Step::Index(index));
                paths(child, here, out);
                here.pop();
            }
        }
        _ => {}
    }
}

fn step<'a>(value: &'a mut Value, step: &Step) -> &'a mut Value {
    match step {
        Step::Key(key) => value.get_mut(key.as_str()).unwrap(),
        Step::Index(index) => value.get_mut(*index).unwrap(),
    }
}

fn read<'a>(mut value: &'a Value, path: &[Step]) -> &'a Value {
    for part in path {
        value = match part {
            Step::Key(key) => &value[key.as_str()],
            Step::Index(index) => &value[*index],
        };
    }
    value
}

fn edits(value: &Value) -> Vec<Edit> {
    let mut list = vec![Edit::Remove, Edit::Replace(Value::Null)];
    match value {
        Value::Number(number) if number.is_f64() => {
            for v in [0.0, -1.0, 1.0, 1e-308, 1e308, f64::MAX, -f64::MAX, 5e-324] {
                list.push(Edit::Replace(json!(v)));
            }
            list.push(Edit::Replace(json!(number.as_f64().unwrap() * 1.5)));
        }
        Value::Number(_) => {
            for v in [0, 1, 2, u64::from(u32::MAX), u64::MAX - 1, u64::MAX] {
                list.push(Edit::Replace(json!(v)));
            }
            list.push(Edit::Replace(json!(-1)));
        }
        Value::String(_) => {
            for v in [
                "",
                "\u{0}",
                "<script>alert(1)</script>",
                "9999-12-31T23:59:59Z",
            ] {
                list.push(Edit::Replace(json!(v)));
            }
            list.push(Edit::Replace(json!("é".repeat(5000))));
        }
        Value::Bool(v) => list.push(Edit::Replace(json!(!v))),
        Value::Array(_) => list.extend([Edit::Replace(json!([])), Edit::Repeat]),
        Value::Object(_) => list.push(Edit::Replace(json!({}))),
        Value::Null => list.extend([Edit::Replace(json!(0)), Edit::Replace(json!(""))]),
    }
    list
}

fn apply(document: &Value, path: &[Step], edit: &Edit) -> Option<Value> {
    let mut document = document.clone();
    let (last, parents) = path.split_last().unwrap();
    let mut parent = &mut document;
    for part in parents {
        parent = step(parent, part);
    }
    match edit {
        Edit::Replace(value) => {
            let target = step(parent, last);
            // Recomputed scores are compared with a rounding tolerance. One
            // unit in the last place is the same claim, not a hostile one.
            let same = match (target.as_f64(), value.as_f64()) {
                (Some(a), Some(b)) if target.is_f64() => (a - b).abs() <= 1e-9 * a.abs(),
                _ => target == value,
            };
            if same {
                return None;
            }
            *target = value.clone();
        }
        Edit::Remove => match last {
            Step::Key(key) => {
                parent.as_object_mut().unwrap().remove(key);
            }
            Step::Index(index) => {
                parent.as_array_mut().unwrap().remove(*index);
            }
        },
        Edit::Repeat => {
            let items = step(parent, last).as_array_mut().unwrap();
            let first = items.first().cloned()?;
            items.push(first);
        }
    }
    Some(document)
}

/// Reports a broken promise in words, or nothing.
fn judge(document: &Value, path: &[Step], key: &AgentKey) -> Option<String> {
    let bytes = serde_json::to_vec(document).unwrap();
    let mut bundle = Bundle::from_json(&bytes).ok()?;
    if bundle.verify_signature().is_ok() {
        return Some("the edited file kept a valid signature".into());
    }
    // Some edits cannot be signed at all, which is a safe outcome.
    bundle.sign(key).ok()?;
    let outcome = validate_bundle(&bundle, true);
    if outcome.verdict.state.is_rankable() {
        return Some(format!("reached {:?}", outcome.verdict.state));
    }
    let page = html::render(&bundle);
    if page.contains("<script>alert(1)") {
        return Some("unescaped text in the report".into());
    }
    performance_diagnostics(&bundle);
    let scored = matches!(path, [Step::Key(root), ..] if root == "scores");
    if scored && outcome.score_card == Some(Ok(())) {
        return Some("a changed score card was reproduced".into());
    }
    None
}

#[test]
fn no_single_edit_to_a_signed_result_is_accepted_or_crashes_a_reader() {
    let stride = std::env::var("DARCBENCH_HOSTILE_STRIDE")
        .ok()
        .map_or(DEFAULT_STRIDE, |raw| {
            raw.parse().expect("a positive stride")
        });
    assert!(stride > 0, "DARCBENCH_HOSTILE_STRIDE must be positive");
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/2026-08");
    let mut documents = Vec::new();
    // Sampling every nth edit must visit the same fields regardless of
    // the filesystem's directory enumeration order.
    let mut files: Vec<_> = std::fs::read_dir(corpus)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort_unstable();
    for path in files {
        if path.extension().is_some_and(|kind| kind == "json") {
            let raw = std::fs::read(&path).unwrap();
            Bundle::from_json(&raw).unwrap().verify_signature().unwrap();
            documents.push(serde_json::from_slice::<Value>(&raw).unwrap());
        }
    }
    assert_eq!(documents.len(), 6);

    let mut cases = Vec::new();
    for (index, document) in documents.iter().enumerate() {
        let mut all = Vec::new();
        paths(document, &mut Vec::new(), &mut all);
        for path in all {
            for edit in edits(read(document, &path)) {
                cases.push((index, path.clone(), edit));
            }
        }
    }
    let generated = cases.len();
    let cases: Vec<_> = cases.into_iter().step_by(stride).collect();
    let key = AgentKey::generate().unwrap();
    let next = AtomicUsize::new(0);
    let exercised = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let broken: Vec<String> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut broken = Vec::new();
                    while let Some((index, path, edit)) =
                        cases.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let Some(edited) = apply(&documents[*index], path, edit) else {
                            continue;
                        };
                        exercised.fetch_add(1, Ordering::Relaxed);
                        let fault = catch_unwind(AssertUnwindSafe(|| judge(&edited, path, &key)))
                            .unwrap_or_else(|_| Some("a reader panicked".into()));
                        if let Some(fault) = fault {
                            let shown: String = format!("{edit:?}").chars().take(60).collect();
                            broken.push(format!("{fault}: {path:?} {shown}"));
                        }
                    }
                    broken
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });
    let applied = exercised.load(Ordering::Relaxed);
    eprintln!(
        "Generated {generated} edits, selected {} at stride {stride}, applied {applied}, skipped {} unchanged or empty cases",
        cases.len(), cases.len() - applied
    );
    assert!(
        broken.is_empty(),
        "{} of {} edits broke a promise:\n{}",
        broken.len(),
        applied,
        broken
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(cases.len() > 500, "only {} edits selected", cases.len());
    assert!(applied > 0, "no edits exercised a reader");
}
