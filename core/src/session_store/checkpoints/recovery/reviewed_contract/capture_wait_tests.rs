use super::*;
use crate::coordinator::retained_reconciliation::retained_phase;

fn sync(f: &Fixture) -> crate::coordinator::model::Task {
    let root = f.root.path();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    f.storage()
        .load_snapshot()
        .unwrap()
        .registry
        .find_task("A")
        .unwrap()
        .clone()
}

#[test]
fn worker_reservation_wait_is_bounded_and_never_charges_a_content_failure() {
    let f = approved();
    let mut capture = reservation::Capture::start(f.root.path(), "other-task").unwrap();
    capture.reserve_owned(f.root.path(), &f.worker).unwrap();
    let before = f.rows();
    let task = sync(&f);
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime.extra["native_context_refresh"], true);
    let mut snapshot = f.storage().load_snapshot().unwrap();
    snapshot
        .registry
        .find_task_mut("A")
        .unwrap()
        .task_runtime
        .extra
        .insert("checkpoint_capture_wait_since".into(), json!(0));
    f.storage().save_snapshot(&snapshot).unwrap();
    for _ in 0..2 {
        let task = sync(&f);
        assert_eq!(task.state, "blocked");
        let extra = &task.task_runtime.extra;
        assert!(!extra.contains_key("native_context_refresh"));
        assert!(!extra.contains_key("context_refresh_attempts"));
        assert_eq!(extra["checkpoint_capture_wait_since"], 0);
        assert_eq!(f.rows(), before);
    }
    drop(capture);
    let task = sync(&f);
    assert_eq!(task.state, "todo");
    assert!(!task
        .task_runtime
        .extra
        .contains_key("checkpoint_capture_wait_since"));
}

// Reconstruct the persisted pre-upgrade stage and its exact fingerprint. An
// unrelated error containing the marker must not open the same recovery path.
fn exhausted(f: &Fixture, suffix: &str) {
    let root = f.root.path();
    let plan = f.store.plan(&f.plan.id).unwrap();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    let old = crate::MaccError::Validation(format!(
        "Session store: MACC-PRD-RESOURCE-WAIT Checkpoint capture in progress for this task or worktree; retry after publication{suffix}"
    ));
    dm::record_refresh_failure(task, &old);
    let fingerprint = dm::digest(&(
        dm::policy(root).unwrap(),
        "main",
        retained_phase(task),
        retry_inputs(root, task),
        None::<String>,
    ));
    let extra = &mut task.task_runtime.extra;
    extra.insert(
        "context_refresh_revision".into(),
        json!([plan.id, plan.graph_version, plan.decision_epoch]),
    );
    extra.insert("context_refresh_attempts".into(), json!(3));
    extra.insert("context_refresh_inputs".into(), json!(fingerprint));
    f.storage().save_snapshot(&snapshot).unwrap();
}

#[test]
fn only_exact_legacy_capture_exhaustion_can_reopen_after_authority_validation() {
    let f = approved();
    exhausted(&f, " (unrelated)");
    let task = sync(&f);
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime.extra["context_refresh_attempts"], 3);
    exhausted(&f, "");
    let task = sync(&f);
    assert_eq!(task.state, "todo");
    assert!(!task
        .task_runtime
        .extra
        .contains_key("context_refresh_attempts"));
}

#[test]
fn capture_wait_preserves_prior_failures_and_the_conflict_limit() {
    let f = approved();
    let before = f.rows();
    std::fs::write(f.worker.join("evidence.txt"), "unapproved replacement").unwrap();
    let first = sync(&f);
    let inputs = &first.task_runtime.extra["context_refresh_inputs"];
    assert_eq!(first.task_runtime.extra["context_refresh_attempts"], 1);
    let capture = reservation::Capture::start(f.root.path(), "A").unwrap();
    for _ in 0..3 {
        let task = sync(&f);
        let extra = &task.task_runtime.extra;
        assert_eq!(extra["native_context_refresh"], true);
        assert_eq!(extra["context_refresh_attempts"], 1);
        assert_eq!(&extra["context_refresh_inputs"], inputs);
    }
    drop(capture);
    for expected in [2, 3, 3] {
        let task = sync(&f);
        assert_eq!(task.state, "blocked");
        let extra = &task.task_runtime.extra;
        assert_eq!(extra["context_refresh_attempts"], expected);
        assert!(!extra.contains_key("native_context_refresh"));
        assert!(!extra.contains_key("checkpoint_capture_wait_since"));
        assert_eq!(f.rows(), before);
    }
}

#[test]
fn legacy_wait_cannot_waive_a_persistent_content_conflict() {
    let f = approved();
    let before = f.rows();
    std::fs::write(f.worker.join("evidence.txt"), "unapproved replacement").unwrap();
    exhausted(&f, "");
    for _ in 0..2 {
        let task = sync(&f);
        assert_eq!(task.state, "blocked");
        assert_eq!(task.task_runtime.extra["context_refresh_attempts"], 3);
        assert_eq!(f.rows(), before);
    }
}
