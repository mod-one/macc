use super::*;

const ATTEMPT: &str = "retained-dev";

fn issued_with_drift(root: &Path) -> SqliteStorage {
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let (ctx, _) = dm::prepare_context(root, "A", "dev", &worker, ATTEMPT)
        .unwrap()
        .unwrap();
    dm::Store::open(root)
        .unwrap()
        .issued(
            &ctx.plan_id,
            ATTEMPT,
            "dev",
            &ctx.render(),
            &dm::policy(root).unwrap(),
        )
        .unwrap();
    fs::write(worker.join("code.txt"), "unreviewed drift").unwrap();
    db
}

fn refusal(root: &Path) -> dm::ResponseResume {
    let gate = dm::check_applied_response_launch(root);
    let jobs = dm::Store::open(root)
        .unwrap()
        .supervisor_responses()
        .unwrap();
    let row = jobs
        .iter()
        .flat_map(|job| &job.resume)
        .find(|r| r.task_id == "A")
        .unwrap();
    assert!(gate.is_err() && row.blocks_launch, "{row:?}");
    assert!(row.worker_started_at.is_none() && row.acknowledged_at.is_none());
    row.clone()
}

#[test]
fn unrelated_live_pid_cannot_suppress_retained_review() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = issued_with_drift(root);
    let mut required = None;
    for pid in [None, Some(i64::from(std::process::id())), None] {
        let mut snapshot = db.load_snapshot().unwrap();
        let task = snapshot.registry.find_task_mut("A").unwrap();
        assert_eq!(task.state, "blocked");
        let rt = &mut task.task_runtime;
        assert_eq!(rt.claim_id.as_deref(), Some(ATTEMPT));
        rt.pid = pid;
        assert!(rt.performer_group.is_none());
        db.save_snapshot(&snapshot).unwrap();
        let row = refusal(root);
        if pid.is_some() {
            assert_eq!(row.status, "waiting_resource", "{row:?}");
            assert!(row.reason.unwrap().contains("PID"));
        } else {
            assert_eq!(row.status, "needs_review", "{row:?}");
            let review = (row.checkpoint_id.unwrap(), row.review_sha256.unwrap());
            assert_eq!(required.get_or_insert_with(|| review.clone()), &review);
        }
    }
}

// Capture the gate while the real performer is waiting on the test provider.
// Defer assertions until the coordinator has been allowed to drain.
#[cfg(target_os = "linux")]
pub(super) fn observe_managed_worker(root: &Path, db: &SqliteStorage) -> impl FnOnce() {
    let gate = dm::check_applied_response_launch(root);
    let jobs = dm::Store::open(root)
        .unwrap()
        .supervisor_responses()
        .unwrap();
    let snapshot = db.load_snapshot().unwrap();
    move || {
        let task = snapshot.registry.find_task("A").unwrap();
        let rt = &task.task_runtime;
        let row = jobs[0].resume.iter().find(|r| r.task_id == "A").unwrap();
        assert_eq!(row.status, "worker_started", "{row:?} {rt:?}");
        gate.unwrap();
        assert!(!row.blocks_launch);
        assert!(row.worker_started_at.is_some());
        assert_eq!(row.attempt_id, rt.claim_id);
        assert!(row.acknowledged_at.is_none());
    }
}

#[test]
#[cfg(target_os = "linux")]
fn live_group_must_match_the_active_assignment() {
    use macc_core::process_ownership::launched_group::{LaunchedGroup, Scope};
    use std::{os::unix::process::CommandExt, process::Stdio};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = issued_with_drift(root);
    let mut run = db.get_latest_coordinator_run().unwrap().unwrap();
    run.status = "running".into();
    run.stop_reason = None;
    run.pid = std::process::id().into();
    db.upsert_coordinator_run(&run).unwrap();
    let generation = uuid::Uuid::new_v4();
    let scope = Scope::PerformerGroup;
    let mut child = Command::new("cat")
        .process_group(0)
        .env(scope.env(), generation.to_string())
        .env("MACC_EVENT_TASK_ID", "A")
        .env("MACC_CLAIM_ID", ATTEMPT)
        .env("COORDINATOR_RUN_ID", &run.run_id)
        .env("COORDINATOR_EPOCH", run.epoch.to_string())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let group = LaunchedGroup::from_child(child.id() as i32, generation, scope);
    let mut snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.state = "claimed".into();
    let rt = &mut task.task_runtime;
    rt.current_phase = Some("dev".into());
    rt.status = Some("running".into());
    rt.started_at = Some(chrono::Utc::now().to_rfc3339());
    rt.pid = Some(group.leader.into());
    rt.performer_group = Some(group);
    for mismatch in [
        "generation",
        "leader",
        "scope",
        "claim",
        "run",
        "epoch",
        "state",
        "status",
    ] {
        let mut candidate = snapshot.clone();
        let task = candidate.registry.find_task_mut("A").unwrap();
        let rt = &mut task.task_runtime;
        let group = rt.performer_group.as_mut().unwrap();
        match mismatch {
            "generation" => group.generation = uuid::Uuid::new_v4(),
            "leader" => rt.pid = Some(std::process::id().into()),
            "scope" => group.scope = Scope::CoordinatorSession,
            "claim" => rt.claim_id = Some("other".into()),
            "run" => rt.run_id = Some("other".into()),
            "epoch" => rt.coordinator_epoch = Some(run.epoch + 1),
            "state" => task.state = "blocked".into(),
            "status" => rt.status = Some("failed".into()),
            _ => unreachable!(),
        }
        db.save_snapshot(&candidate).unwrap();
        assert_eq!(refusal(root).status, "waiting_resource", "{mismatch}");
    }
    assert!(child.wait().unwrap().success());
}
