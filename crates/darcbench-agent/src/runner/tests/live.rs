//! Integration tests that can start production workloads. Always run these
//! on a dedicated machine, serially, with the normal admission checks.
//! CI runs this group explicitly and fails if any test is missing.

use super::*;

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quick_cpu_subset_produces_a_signed_custom_bundle() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run should start");

    assert_eq!(handle.state(), RunState::Completed);

    let bundle = handle.bundle().expect("bundle");
    assert_eq!(bundle.modules.len(), 1);
    assert_eq!(bundle.modules[0].metrics.len(), 10, "cpu.mixed");
    bundle
        .verify_signature()
        .expect("the bundle must be signed and verifiable");
    assert!(bundle.run.comparability_not_recorded.is_empty());
    assert!(
        darcbench_report::bundle::verified_comparability_record(&bundle.modules[0])
            .expect("valid comparability record")
            .is_some()
    );

    // Compute score exists; total is not standard because only one
    // category was measured.
    assert!(bundle
        .scores
        .category(darcbench_scoring::CategoryKey::Compute)
        .is_some());
    assert!(!bundle.scores.total_is_standard);
    assert!(
        bundle.scores.uncalibrated,
        "the shipped model is not calibrated"
    );
    assert_eq!(bundle.run.profile, Profile::Custom);
    assert_eq!(bundle.run.workload_profile, Some(Profile::Quick));
    assert_eq!(bundle.verdict.state, ResultState::Custom);
    assert!(!bundle.verdict.state.is_rankable());

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

/// The endurance profile is the only one that repeats, and repeating is the
/// entire mechanism: a decline that takes forty minutes to appear cannot be
/// seen by measuring harder for three.
///
/// Run with the shortest permitted target against one cheap module, so the
/// test exercises the cycle loop, the cycle tagging and the retention
/// computation without spending an hour. The minimum-cycles rule is what
/// makes that possible: the run completes two cycles even though the target
/// elapses during the first.
#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycling_run_repeats_its_modules_and_measures_what_it_retained() {
    let manager = manager();
    let handle = manager
        .run_to_completion(
            Profile::Endurance,
            one_module(),
            Some(ENDURANCE_MIN_MINUTES),
        )
        .await
        .expect("run should start");

    let bundle = handle.bundle().expect("bundle");
    assert_eq!(
        handle.state(),
        RunState::Completed,
        "stopped after {} ms with {} attempts, reason {:?}",
        bundle.run.duration_ms,
        bundle.modules.len(),
        bundle.run.stopped_because
    );
    assert!(
        bundle.modules.len() >= MIN_ENDURANCE_CYCLES as usize,
        "a cycling run must complete at least {MIN_ENDURANCE_CYCLES} cycles, got {}",
        bundle.modules.len()
    );
    let cycles: Vec<u32> = bundle.modules.iter().map(|m| m.cycle).collect();
    assert_eq!(
        cycles,
        (0..bundle.modules.len() as u32).collect::<Vec<_>>(),
        "cycles must be tagged in order; without the tag the same module id \
         appears repeatedly with no way to compare the passes"
    );

    let sustained = bundle
        .scores
        .sustained
        .as_ref()
        .expect("a cycling run must report what it retained");
    assert_eq!(sustained.cycles, bundle.modules.len());
    assert_eq!(
        sustained.scored_cycle,
        bundle.modules.len() as u32 - 1,
        "the published figures are the sustained ones, not the opening burst"
    );
    assert!(
        sustained.retention > 0.0 && sustained.retention.is_finite(),
        "got {}",
        sustained.retention
    );
    assert!(!sustained.by_metric.is_empty());

    let diagnosis = bundle
        .sustained_diagnosis
        .as_ref()
        .expect("a cycling run must explain its retention, including when nothing went wrong");
    assert!(!diagnosis.explanation.is_empty());
    let windows = &bundle.telemetry.cycle_windows;
    assert_eq!(windows.len(), cycles.len());
    let mut end = 0;
    for (cycle, window) in cycles.iter().zip(windows) {
        assert_eq!(*cycle, window.cycle);
        assert!(end <= window.start && window.start <= window.end);
        assert!(window.end <= bundle.telemetry.samples);
        end = window.end;
    }
    let history = manager
        .stored_events(&handle.id, None)
        .expect("signed event stream");
    let projections: Vec<_> = history
        .iter()
        .filter_map(|e| match &e.event {
            Event::ScoreProvisional(score) => Some(score),
            _ => None,
        })
        .collect();
    assert_eq!(projections.len(), bundle.modules.len());
    for (i, score) in projections.into_iter().enumerate() {
        let expected = manager
            .model()
            .score_run(bundle.run.profile, &bundle.modules[..=i]);
        assert_eq!(score, &expected.to_event(true));
    }
    let ticks = history
        .iter()
        .filter(|event| matches!(event.event, Event::ModuleTelemetry(_)))
        .count();
    assert_eq!(ticks, bundle.telemetry.samples);
    assert_eq!(handle.summary().progress, 1.0);
    assert!(handle.telemetry.lock().unwrap().is_empty());
    let attempts = handle.results.lock().unwrap();
    assert!(attempts.scoring_view().is_empty());
    assert_eq!(attempts.restore_bytes(), 0);
    drop(attempts);
    assert_eq!(handle.record.lock().unwrap().ndjson.retained_bytes(), 0);
    assert_eq!(&*manager.stored_bundle(&handle.id).unwrap(), bundle);

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

/// Every other profile runs once, and must be completely unaffected by the
/// machinery above.
#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_non_cycling_run_stays_a_single_pass_with_no_retention_claim() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run should start");
    assert_eq!(handle.state(), RunState::Completed);

    let bundle = handle.bundle().expect("bundle");
    assert_eq!(bundle.modules.len(), 1);
    assert_eq!(bundle.modules[0].cycle, 0);
    assert!(
        bundle.scores.sustained.is_none(),
        "a run that was never given time to decline has not shown that it would not"
    );
    assert!(bundle.sustained_diagnosis.is_none());
    assert!(bundle.telemetry.cycle_windows.is_empty());
    assert!(bundle.run.stopped_because.is_none());

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_stream_is_gapless_and_terminates() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run");
    assert_eq!(handle.state(), RunState::Completed);

    let events = handle.events_since(None).expect("events");
    assert!(events.len() > 20, "only {} events", events.len());
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.seq, index as u64, "sequence numbers must be gapless");
        assert_eq!(event.protocol, PROTOCOL_VERSION);
        assert_eq!(event.run_id, handle.id);
    }
    assert!(events.first().is_some_and(|e| e.kind() == "run.created"));
    assert!(events.last().is_some_and(|e| e.event.is_stream_terminal()));

    // The ordered lifecycle a client depends on.
    let kinds: Vec<&str> = events.iter().map(|e| e.kind()).collect();
    for expected in [
        "run.created",
        "run.preflight.started",
        "run.preflight.completed",
        "module.started",
        "module.sample",
        "module.completed",
        "score.provisional",
        "score.final",
        "run.completed",
    ] {
        assert!(
            kinds.contains(&expected),
            "missing `{expected}` in {kinds:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_run_may_be_active_at_a_time() {
    let manager = manager();
    let first = manager
        .start(quick_plan(&manager), false)
        .expect("first run");
    let second = manager.start(quick_plan(&manager), false);
    assert!(matches!(second, Err(RunError::AlreadyRunning(_))));

    first.cancel();
    while !first.state().is_terminal() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Once the first is terminal, a new run is allowed again.
    let third = manager.start(quick_plan(&manager), false);
    assert!(third.is_ok());
    if let Ok(handle) = third {
        handle.cancel();
        while !handle.state().is_terminal() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_produces_a_terminal_invalid_bundle() {
    let manager = manager();
    let handle = manager.start(quick_plan(&manager), false).expect("run");

    // Wait for the run to actually reach `Running` rather than sleeping a
    // fixed interval and hoping. The fixed 400 ms this replaces was enough
    // on an idle machine and not enough under the full suite, where dozens
    // of tests compete for the same cores: preflight had not finished, the
    // cancel landed on a run that was still in `Preflight`, and the test
    // failed for a reason that had nothing to do with what it tests.
    //
    // Cancelling from `Preflight` is a legitimate thing to do and reaches a
    // different path; this test is about cancelling work in progress, so it
    // says so instead of timing it.
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let started = || {
        handle
            .events
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .replay
            .iter()
            .any(|e| matches!(e.event, Event::ModuleStarted(_)))
    };
    while !started() && !handle.state().is_terminal() && Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(started(), "cancellation requires a module in progress");
    assert_eq!(
        handle.state(),
        RunState::Running,
        "run never reached Running, so this would not be testing cancellation of work"
    );
    handle.note_contention(&Warning {
        code: WarningCode::ExternalLoad,
        message: "Controlled contention during a cancelled attempt".into(),
        metric_key: None,
    });
    handle.cancel();

    // A liveness bound, not a performance assertion: it exists so a run
    // that never terminates fails the test instead of hanging it, and it
    // costs nothing when the run terminates promptly. Generous because
    // finalising - signing, rendering, writing - competes with the rest of
    // the suite for the same cores, and this failed at 30 s having reached
    // `Finalizing`, which is the run working correctly and slowly.
    let deadline = Instant::now() + std::time::Duration::from_secs(120);
    while !handle.state().is_terminal() && Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(
        handle.state(),
        RunState::Cancelled,
        "a cancelled run must reach a terminal state"
    );
    let bundle = handle
        .bundle()
        .expect("a cancelled run still produces a bundle");
    assert_eq!(bundle.verdict.state, ResultState::Invalid);
    bundle.verify_signature().expect("signed cancellation");
    let attempt = bundle.modules.last().expect("cancelled attempt");
    assert_eq!(attempt.status, ModuleStatus::Cancelled);
    assert_eq!(attempt.cycle, 0);
    assert_eq!(handle.summary().progress, 0.0);
    assert!(attempt.metrics.is_empty());
    assert!(attempt.error.is_none());
    assert!(attempt
        .warnings
        .iter()
        .any(|w| w.code == WarningCode::ExternalLoad));
    assert!(darcbench_report::verify_offline(bundle).evidence.is_ok());
    assert!(bundle
        .verdict
        .reasons
        .contains(&darcbench_protocol::VerdictReason::Interrupted));
    // Cancellation must not corrupt the event stream.
    let events = handle.events_since(None).expect("events");
    assert!(events.last().is_some_and(|e| e.event.is_stream_terminal()));

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

/// A run that reports itself terminal must already have its artifacts on
/// disk.
///
/// Regression: the terminal state was published before `events.ndjson` was
/// written, so anything that waits for completion and then reads the run
/// directory - `darcbench run`, and the Phase 5 uploader - could observe a
/// finished run with a missing event log.
#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn artifacts_are_written_under_the_run_directory() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run");
    assert_eq!(handle.state(), RunState::Completed);

    let dir = manager.state_dir.join("runs").join(handle.id.as_str());
    for name in ["bundle.json", "report.html", "events.ndjson"] {
        let path = dir.join(name);
        assert!(path.exists(), "{} was not written", path.display());
        assert!(std::fs::metadata(&path)
            .map(|m| m.len() > 0)
            .unwrap_or(false));
    }

    // The persisted bundle must verify after being read back from disk.
    let raw = std::fs::read_to_string(dir.join("bundle.json")).expect("read");
    let reloaded: Bundle = serde_json::from_str(&raw).expect("parse");
    reloaded
        .verify_signature()
        .expect("persisted bundle must verify");

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

/// A completed run must be listable without opening its bundle, and the
/// index must agree with what is on disk.
#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_completed_run_is_indexed_and_survives_a_new_manager() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run");
    assert_eq!(handle.state(), RunState::Completed);

    let indexed = manager
        .index()
        .get(handle.id.as_str())
        .expect("index query")
        .expect("the run that just finished must be in the index");
    assert_eq!(indexed.profile, Profile::Custom.as_str());
    assert_eq!(
        indexed.bundle_digest,
        handle.bundle().and_then(|b| b.digest().ok()).unwrap(),
        "the index must name the bundle it indexed"
    );

    // The point of `reconcile`: a second process, with its own index,
    // rebuilds the same history from the bundles alone. This is also the
    // regression the merged run list depends on - a fresh `serve` used to
    // report zero runs next to a directory full of them.
    let second = Arc::new(RunManager::new(
        manager.state_dir.clone(),
        manager.key.clone(),
    ));
    assert!(
        second.list().is_empty(),
        "a new manager has executed no runs of its own"
    );
    second.reconcile_index();
    let rebuilt = second
        .index()
        .list(10)
        .expect("list")
        .into_iter()
        .map(|run| run.run_id)
        .collect::<Vec<_>>();
    assert_eq!(rebuilt, vec![handle.id.to_string()]);

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persisted_event_log_contains_the_terminal_event() {
    // Regression: the event log used to be written inside `persist`, which
    // runs before `run.completed` is emitted, so the file on disk was
    // missing the terminal event and a consumer replaying from it could
    // never tell the run had finished.
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run");
    assert_eq!(handle.state(), RunState::Completed);
    let path = manager
        .state_dir
        .join("runs")
        .join(handle.id.as_str())
        .join("events.ndjson");

    let raw = std::fs::read_to_string(&path).expect("event log");
    let events: Vec<darcbench_protocol::Envelope> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid envelope"))
        .collect();

    assert!(!events.is_empty());
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.seq, index as u64, "persisted log must be gapless");
    }
    let last = events.last().expect("last");
    assert!(
        last.event.is_stream_terminal(),
        "persisted log must end with a terminal event, ended with `{}`",
        last.kind()
    );

    // `final_seq` must account for every event, including itself.
    let in_memory = handle.events_since(None).expect("events");
    assert_eq!(
        events.len(),
        in_memory.len(),
        "disk log must match the in-memory stream"
    );

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_returns_only_newer_events() {
    let manager = manager();
    let handle = manager
        .run_to_completion(Profile::Quick, one_module(), None)
        .await
        .expect("run");
    assert_eq!(handle.state(), RunState::Completed);
    let all = handle.events_since(None).expect("all");
    let after_five = handle.events_since(Some(5)).expect("subset");
    assert_eq!(after_five.len(), all.len() - 6);
    assert!(after_five.iter().all(|e| e.seq > 5));

    let _ = std::fs::remove_dir_all(&manager.state_dir);
}

/// The single-run guard must hold under concurrent starts.
///
/// Regression: the check used a read lock that was released before the
/// write lock that inserted the handle, so two simultaneous requests could
/// both see an idle agent and both spawn a CPU-saturating benchmark.
#[ignore = "starts real workloads, requires a dedicated host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_starts_cannot_both_win_the_single_run_slot() {
    let manager = manager();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let manager = manager.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            manager.start(quick_plan(&manager), false).is_ok()
        }));
    }

    let mut accepted = 0;
    for task in tasks {
        if task.await.unwrap_or(false) {
            accepted += 1;
        }
    }
    assert_eq!(
        accepted, 1,
        "exactly one concurrent start may be accepted, got {accepted}"
    );
    assert_eq!(
        manager.list().len(),
        1,
        "a rejected start must not leave a run behind"
    );

    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&manager.state_dir);
}
