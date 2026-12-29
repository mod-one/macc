use super::*;
use macc_core::coordinator::model::Task;
use macc_core::process_ownership::launched_group::{LaunchedGroup, Scope};
use serde_json::json;
use tick_progress::recovery::Step;

#[test]
fn only_new_recovery_milestones_extend_observation_and_extensions_are_bounded() {
    use tick_progress::recovery::{Milestone, STARTUP};
    let run = run();
    let mut tick = tick_progress::TickProgress {
        run_id: run.run_id.clone(),
        pid: run.pid as u32,
        epoch: run.epoch,
        stage: STARTUP.into(),
        since_ms: 0,
        process_identity: Some("initial".into()),
        activity: None,
        recovery: Default::default(),
    };
    let mut progress = RecoveryProgress::new(Duration::from_secs(300), Duration::ZERO);
    let mut observe =
        |tick: &mut tick_progress::TickProgress, task: &str, step, when: i64, now: i64| {
            tick.recovery.insert(
                task.into(),
                Milestone {
                    step,
                    at_ms: when * 1000,
                },
            );
            progress.observe(
                Duration::from_secs(now as u64),
                now * 1000,
                &run,
                tick,
                &["A".into()],
            );
            progress.deadline.as_secs()
        };
    tick.epoch -= 1;
    assert_eq!(observe(&mut tick, "A", Step::Finalized, 100, 100), 300);
    tick.epoch += 1;
    tick.recovery.clear();
    assert_eq!(observe(&mut tick, "B", Step::Finalized, 150, 150), 300);
    assert_eq!(
        observe(&mut tick, "A", Step::RetainedSnapshot, 210, 250),
        510
    );
    assert_eq!(
        observe(&mut tick, "A", Step::RetainedSnapshot, 310, 310),
        510
    );
    tick.process_identity = Some("reused-pid".into());
    assert_eq!(observe(&mut tick, "A", Step::Finalized, 400, 400), 510);
    tick.process_identity = Some("initial".into());
    assert_eq!(observe(&mut tick, "A", Step::MergeValidated, 450, 480), 750);
    assert_eq!(observe(&mut tick, "A", Step::SnapshotPinned, 550, 550), 750);
    assert_eq!(
        observe(&mut tick, "A", Step::CheckoutPublished, 700, 700),
        1000
    );
    assert_eq!(
        observe(&mut tick, "A", Step::CheckpointPublished, 950, 950),
        1200
    );
    assert_eq!(
        observe(&mut tick, "A", Step::RegistryPublished, 1150, 1150),
        1200
    );
}

fn run() -> CoordinatorRun {
    CoordinatorRun {
        run_id: "new".into(),
        pid: 123,
        hostname: "test".into(),
        started_at: "2026-01-01T10:00:00Z".into(),
        last_tick_at: None,
        stopped_at: None,
        status: "running".into(),
        epoch: 2,
        version: "test".into(),
        stop_reason: None,
    }
}

fn database(root: &std::path::Path) -> SqliteStorage {
    SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ))
}

fn task(id: &str, state: &str, run_id: &str) -> Task {
    let mut t = Task {
        id: id.into(),
        state: state.into(),
        ..Default::default()
    };
    let rt = &mut t.task_runtime;
    rt.run_id = Some(run_id.into());
    rt.coordinator_epoch = Some(if run_id == "new" { 2 } else { 1 });
    rt.claim_id = Some("retained".into());
    rt.extra
        .insert("decision_context".into(), json!({"phase":"dev"}));
    if state == "blocked" {
        rt.last_error_code = Some("E902".into());
        rt.last_error = Some("E902: retained worker cannot resume".into());
    }
    t
}

fn receipt(db: &SqliteStorage, id: &str, run: &str, epoch: i64, phase: &str, kind: &str) {
    db.append_event(&json!({
        "event_id":format!("{id}-{run}-{epoch}-{phase}-{kind}"),
        "run_id":run, "coordinator_epoch":epoch, "source":"coordinator:native",
        "task_id":id, "type":kind, "phase":phase, "status":"started"
    }))
    .unwrap();
}

#[test]
fn all_current_failures_win_over_old_waits_and_real_progress_in_both_orders() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let mut registry = TaskRegistry::default();
    registry.tasks = vec![
        task("OLD", "blocked", "old"),
        task("FRESH", "blocked", "new"),
        task("ACTIVE", "testing", "old"),
        task("OTHER", "blocked", "new"),
    ];
    registry.tasks[3].task_runtime.last_error_message = Some("current failure".into());
    receipt(&db, "ACTIVE", "new", 2, "test", "phase_dispatched");
    let mut ids = vec![
        "OLD".into(),
        "ACTIVE".into(),
        "OTHER".into(),
        "FRESH".into(),
    ];
    let failure = resumed(&run(), "old", &registry, &ids, &db)
        .unwrap_err()
        .to_string();
    assert!(failure.contains("FRESH: E902") && failure.contains("OTHER: current failure"));
    assert!(!failure.contains("OLD"));
    ids.reverse();
    assert_eq!(
        resumed(&run(), "old", &registry, &ids, &db)
            .unwrap_err()
            .to_string(),
        failure
    );
    assert!(!resumed(
        &run(),
        "old",
        &registry,
        &["OLD".into(), "ACTIVE".into()],
        &db
    )
    .unwrap());
    assert!(resumed(&run(), "old", &registry, &["ACTIVE".into()], &db).unwrap());
    // Native phases reuse the original dev claim even when they fail again.
    receipt(&db, "OLD", "new", 2, "fix", "phase_dispatched");
    assert!(resumed(&run(), "old", &registry, &["OLD".into()], &db)
        .unwrap_err()
        .to_string()
        .contains("OLD: E902"));
}

#[test]
fn retained_states_and_preparation_are_not_new_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let mut registry = TaskRegistry::default();
    let ids = ["A".into()];
    receipt(&db, "A", "old", 1, "test", "phase_dispatched");
    receipt(&db, "A", "new", 1, "test", "phase_dispatched");
    receipt(&db, "A", "new", 2, "test", "phase_started");
    receipt(&db, "B", "new", 2, "test", "phase_dispatched");
    for id in ["old", "new"] {
        for state in [
            "todo",
            "claimed",
            "in_progress",
            "implemented",
            "testing",
            "reviewing",
            "changes_requested",
            "pr_open",
            "queued",
            "merged",
        ] {
            registry.tasks = vec![task("A", state, id)];
            assert!(
                !resumed(&run(), "old", &registry, &ids, &db).unwrap(),
                "{state} from {id}"
            );
        }
    }
}

#[test]
fn observed_attempts_can_reuse_a_claim_and_leave_a_sibling_queued() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let mut registry = TaskRegistry::default();
    for (state, phase) in [
        ("testing", "test"),
        ("reviewing", "review"),
        ("changes_requested", "fix"),
        ("queued", "merge"),
        ("in_progress", "dev"),
    ] {
        registry.tasks = vec![
            task("WAITING", "todo", "old"),
            task(phase, state, if phase == "dev" { "new" } else { "old" }),
        ];
        let ids = ["WAITING".into(), phase.into()];
        assert!(!resumed(&run(), "old", &registry, &ids, &db).unwrap());
        receipt(
            &db,
            phase,
            "new",
            2,
            phase,
            if phase == "dev" {
                "task_dispatched"
            } else {
                "phase_dispatched"
            },
        );
        assert!(resumed(&run(), "old", &registry, &ids, &db).unwrap());
        assert!(!resumed(&run(), "new", &registry, &ids, &db).unwrap());
        let mut stopped = run();
        stopped.status = "blocked".into();
        assert!(resumed(&stopped, "old", &registry, &ids, &db).is_err());
    }
}

#[tokio::test]
async fn successful_run_must_belong_to_the_managed_child() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(dir.path());
    let db = database(dir.path());
    let mut completed = run();
    completed.status = "success".into();
    db.upsert_coordinator_run(&completed).unwrap();
    let results = paths.macc_dir.join("state/managed-command-results");
    std::fs::create_dir_all(&results).unwrap();
    let ready = results.join("run-42.ready");
    std::fs::write(results.join("run-42.exit"), "0").unwrap();
    let policy = super::super::StopPolicy::default();
    let ids = ["A".into()];
    let launch = ManagedLaunch {
        group: LaunchedGroup::from_child(42, uuid::Uuid::new_v4(), Scope::CoordinatorSession),
        started: Instant::now(),
        preparation_timeout: Duration::ZERO,
    };
    let check = || {
        wait(
            &paths,
            &policy,
            "old",
            &launch,
            &ids,
            Duration::ZERO,
            || Ok(()),
        )
    };
    std::fs::write(&ready, "456").unwrap();
    assert!(check()
        .await
        .unwrap_err()
        .to_string()
        .contains("not observed"));
    std::fs::write(ready, completed.pid.to_string()).unwrap();
    check().await.unwrap();
}

#[test]
fn readiness_cannot_restart_a_frozen_budget_or_replay_another_run() {
    use tick_progress::recovery::{Milestone, STARTUP, SYNC};
    let mut run = run();
    let mut tick = tick_progress::TickProgress {
        run_id: run.run_id.clone(),
        pid: run.pid as u32,
        epoch: run.epoch,
        stage: STARTUP.into(),
        since_ms: 0,
        process_identity: Some("child".into()),
        activity: None,
        recovery: Default::default(),
    };
    let mut progress = RecoveryProgress::new(Duration::from_secs(30), Duration::from_secs(30));
    let mut sample =
        |run: &CoordinatorRun, tick: &mut tick_progress::TickProgress, step, now: i64| {
            tick.recovery.insert(
                "A".into(),
                Milestone {
                    step,
                    at_ms: now * 1000,
                },
            );
            progress.observe(
                Duration::from_secs(now as u64),
                now * 1000,
                run,
                tick,
                &["A".into()],
            );
            progress.deadline.as_secs()
        };
    assert_eq!(sample(&run, &mut tick, Step::SnapshotPinned, 3), 33);
    assert_eq!(sample(&run, &mut tick, Step::CheckoutAuthorized, 20), 50);
    tick.stage = SYNC.into();
    assert_eq!(sample(&run, &mut tick, Step::CheckoutAuthorized, 41), 50);
    // Even a matching tick/run pair must belong to the original launch.
    run.epoch += 1;
    tick.epoch = run.epoch;
    assert_eq!(sample(&run, &mut tick, Step::Finalized, 43), 50);
    run.epoch -= 1;
    tick.epoch = run.epoch;
    run.run_id = "another".into();
    tick.run_id.clone_from(&run.run_id);
    assert_eq!(sample(&run, &mut tick, Step::Finalized, 44), 50);
    run.run_id = "new".into();
    tick.run_id.clone_from(&run.run_id);
    assert_eq!(sample(&run, &mut tick, Step::CheckoutWritten, 51), 50);
}

#[cfg(unix)]
#[tokio::test]
async fn frozen_launcher_times_out_before_ready_without_being_killed() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(dir.path());
    let db = database(dir.path());
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("10");
    // SAFETY: setsid is async-signal-safe and acts only on this child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    let launch = ManagedLaunch {
        group: LaunchedGroup::from_child(
            child.id() as i32,
            uuid::Uuid::new_v4(),
            Scope::CoordinatorSession,
        ),
        started: Instant::now() - Duration::from_secs(31),
        preparation_timeout: Duration::ZERO,
    };
    let mut current = run();
    current.pid = child.id().into();
    db.upsert_coordinator_run(&current).unwrap();
    let policy = super::super::StopPolicy::default();
    let result = wait(
        &paths,
        &policy,
        "old",
        &launch,
        &["A".into()],
        Duration::from_secs(30),
        || panic!("not ready"),
    )
    .await;
    let live = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    child.wait().unwrap();
    assert!(live);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("Coordinator readiness timed out"));
}
