use super::*;
use crate::coordinator::model::TaskRegistry;
use crate::coordinator::WorkflowState;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository whose `main` gained a sibling's change to `shared.txt` while
/// the retained worktree holds uncommitted work on the same line.
fn conflicted() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "T"]);
    std::fs::write(root.join("shared.txt"), "base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let kept = root.join("kept");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task-a",
            kept.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(kept.join("shared.txt"), "task A\n").unwrap();
    std::fs::write(root.join("shared.txt"), "sibling\n").unwrap();
    git(root, &["commit", "-qam", "sibling merged"]);
    (tmp, kept)
}

fn task(kept: &Path, state: &str, phase: &str) -> Task {
    serde_json::from_value(serde_json::json!({
        "id": "A", "state": state, "tool": "fake",
        "worktree": {"worktree_path": kept, "branch": "task-a", "base_branch": "main"},
        "task_runtime": {"current_phase": phase}
    }))
    .unwrap()
}

/// Pin the retained content the way reconciliation does and return its message.
fn conflict_message(kept: &Path) -> String {
    let tree = crate::git::worktree_content_tree(kept).unwrap();
    let head = git(kept, &["rev-parse", "HEAD"]);
    let snapshot = git(kept, &["commit-tree", &tree, "-p", &head, "-m", "snapshot"]);
    git(
        kept,
        &["update-ref", "refs/macc/recovery/snap-idx", &snapshot],
    );
    "Repair conflicts with retained task; worker unchanged, original work at refs/macc/recovery/snap-idx. Resolve the three-way conflict before unblocking: x".into()
}

#[test]
fn a_conflict_with_merged_work_starts_one_resolution_phase_only() {
    let (tmp, kept) = conflicted();
    let mut task = task(&kept, "blocked", "dev");
    let attempt = detect(tmp.path(), &task, "main", &conflict_message(&kept)).expect("conflict");
    assert_eq!(attempt.paths, vec!["shared.txt"]);
    assert_eq!(attempt.backup, "refs/macc/recovery/snap-idx");
    assert_eq!(attempt.resume_phase, "dev");
    assert!(detect(tmp.path(), &task, "main", "some other failure").is_none());

    start(&mut task, attempt.clone()).unwrap();
    assert_eq!(task.workflow_state(), Some(WorkflowState::ChangesRequested));
    assert!(repairing(&task));
    let prompt = prompt(&task, "fake").unwrap();
    assert!(prompt.contains("Resolve the conflict only"));
    assert!(prompt.contains("shared.txt"));
    assert!(prompt.contains("refs/macc/recovery/snap-idx"));

    // Even with no review budget left, the attempt runs as a fix phase.
    let plan = crate::coordinator::engine::plan_task(&task, Some(0), &Default::default(), false);
    assert!(matches!(
        plan,
        crate::coordinator::engine::AdvancePlan::RunPhase(t) if t.mode == "fix"
    ));

    // A second conflict never gets a second attempt.
    let why = start(&mut task, attempt).unwrap_err();
    assert!(why.contains("already used"), "{why}");
}

fn registry(task: Task) -> serde_json::Value {
    TaskRegistry {
        tasks: vec![task],
        ..Default::default()
    }
    .to_value()
    .unwrap()
}

fn finish(root: &Path, task: Task) -> Task {
    let mut value = registry(task);
    after_fix(root, &mut value, "A").unwrap();
    TaskRegistry::from_value(&value).unwrap().tasks.remove(0)
}

#[test]
fn an_unverified_resolution_blocks_for_the_operator() {
    let (tmp, kept) = conflicted();
    let mut task = task(&kept, "blocked", "dev");
    let attempt = detect(tmp.path(), &task, "main", &conflict_message(&kept)).unwrap();
    start(&mut task, attempt).unwrap();
    // The phase "succeeded" but merged nothing.
    task.set_workflow_state(WorkflowState::InProgress);
    let task = finish(tmp.path(), task);
    assert_eq!(task.workflow_state(), Some(WorkflowState::Blocked));
    let message = task.task_runtime.last_error_message.clone().unwrap();
    assert!(
        message.contains("Automatic conflict resolution failed"),
        "{message}"
    );
    assert!(message.contains("not merged"), "{message}");
    assert_eq!(attempt_status(&task), "failed");
}

fn attempt_status(task: &Task) -> String {
    super::attempt(task).unwrap().status
}

#[test]
fn a_verified_resolution_resumes_the_task_behind_a_fresh_review() {
    let (tmp, kept) = conflicted();
    let mut task = task(&kept, "blocked", "dev");
    let attempt = detect(tmp.path(), &task, "main", &conflict_message(&kept)).unwrap();
    start(&mut task, attempt).unwrap();

    // What the agent does: commit, merge, leave markers first...
    git(&kept, &["commit", "-qam", "retained work"]);
    let out = Command::new("git")
        .current_dir(&kept)
        .args(["merge", "-q", "main"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    task.set_workflow_state(WorkflowState::InProgress);
    let attempt = super::attempt(&task).unwrap();
    assert!(verify(&kept, &attempt).is_err(), "unmerged paths must fail");

    // ...then resolve keeping both sides.
    std::fs::write(kept.join("shared.txt"), "sibling\ntask A\n").unwrap();
    git(&kept, &["commit", "-qam", "merge main"]);
    verify(&kept, &attempt).unwrap();

    let task = finish(tmp.path(), task);
    assert_eq!(task.workflow_state(), Some(WorkflowState::Todo));
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("dev"));
    assert!(task.is_awaiting_repair_resume());
    assert!(task
        .task_runtime
        .extra
        .contains_key("review_refresh_required"));
    assert_eq!(attempt_status(&task), "resolved");
    assert!(!repairing(&task));
}

#[test]
fn markers_left_in_a_committed_file_fail_verification() {
    let (tmp, kept) = conflicted();
    let task = task(&kept, "blocked", "dev");
    let attempt = detect(tmp.path(), &task, "main", &conflict_message(&kept)).unwrap();
    git(&kept, &["commit", "-qam", "retained work"]);
    let _ = Command::new("git")
        .current_dir(&kept)
        .args(["merge", "-q", "main"])
        .output();
    git(&kept, &["commit", "-qam", "merge with markers"]);
    let why = verify(&kept, &attempt).unwrap_err();
    assert!(
        why.contains("conflict markers remain in shared.txt"),
        "{why}"
    );
}

#[test]
fn an_interrupted_resolution_phase_keeps_its_attempt() {
    let (tmp, kept) = conflicted();
    let mut task = task(&kept, "blocked", "dev");
    let attempt = detect(tmp.path(), &task, "main", &conflict_message(&kept)).unwrap();
    start(&mut task, attempt).unwrap();
    task.set_workflow_state(WorkflowState::Blocked);
    task.task_runtime
        .extra
        .insert("native_context_refresh".into(), serde_json::json!(true));
    let task = finish(tmp.path(), task);
    assert!(repairing(&task));
}

#[test]
fn a_sibling_merge_reports_parked_work_that_now_conflicts() {
    let (tmp, kept) = conflicted();
    let root = tmp.path();
    let value = registry(task(&kept, "blocked", "dev"));
    warn_parked_conflicts(root, &value, "B");
    let events = std::fs::read_to_string(root.join(".macc/log/events.jsonl")).unwrap_or_default();
    let storage = crate::coordinator_storage::SqliteStorage::new(
        crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
            &crate::ProjectPaths::from_root(root),
        ),
    );
    let recorded = storage
        .load_recent_events(10)
        .unwrap_or_default()
        .iter()
        .any(|e| e.event_type == "retained_conflict_detected" && e.task_id.as_deref() == Some("A"))
        || events.contains("retained_conflict_detected");
    assert!(recorded, "a conflict warning is recorded for A");
    // Read-only: the retained worktree is untouched.
    assert_eq!(
        std::fs::read_to_string(kept.join("shared.txt")).unwrap(),
        "task A\n"
    );
    assert!(git(&kept, &["status", "--porcelain"]).contains("shared.txt"));
}
