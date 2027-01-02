use super::*;
use crate::coordinator::model::TaskWorktree;
use crate::coordinator_storage::{
    CoordinatorSnapshot, CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage,
};
use crate::ProjectPaths;

fn fixture() -> (tempfile::TempDir, Task) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]).unwrap();
    git(root, &["config", "user.name", "Test"]).unwrap();
    git(root, &["config", "user.email", "test@example.invalid"]).unwrap();
    std::fs::write(root.join(".gitignore"), ".macc/\n*.cache\n").unwrap();
    std::fs::write(
        root.join("source.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    std::fs::write(root.join("prerequisite.txt"), "broken\n").unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "initial"]).unwrap();
    let worker = root.join(".macc/worktree/worker-01");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "ai/fake/worker-01",
            worker.to_str().unwrap(),
        ],
    )
    .unwrap();
    std::fs::create_dir_all(worker.join(".macc")).unwrap();
    let task = Task {
        id: "ROOT".into(),
        state: "blocked".into(),
        tool: Some("fake".into()),
        worktree: Some(TaskWorktree {
            branch: Some("ai/fake/worker-01".into()),
            base_branch: Some("main".into()),
            worktree_path: Some(worker.to_string_lossy().into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    (tmp, task)
}

#[test]
fn protocol_unblock_resumes_review_on_the_retained_branch_without_restarting_dev() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    git(
        &worker,
        &["commit", "--allow-empty", "-qm", "retained implementation"],
    )
    .unwrap();
    let head = git(&worker, &["rev-parse", "HEAD"]).unwrap();
    task.task_runtime.current_phase = Some("review".into());
    task.task_runtime.set_last_error_details(
        "E103",
        "output_protocol",
        "Missing exact MACC_DECISION_ACK",
    );
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    db.save_snapshot(&snapshot).unwrap();
    let cfg = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    crate::service::coordinator_workflow::coordinator_unblock_task(
        &paths,
        Some(&cfg),
        &Default::default(),
        "ROOT",
        "Runtime projection repaired; rerun review",
    )
    .unwrap();
    let registry = db.load_snapshot().unwrap().registry;
    let task = registry.find_task("ROOT").unwrap();
    assert_eq!(task.state, "reviewing");
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("review"));
    assert!(task.task_runtime.last_error_code.is_none());
    assert_eq!(
        git(&worker, &["branch", "--show-current"]).unwrap(),
        "ai/fake/worker-01"
    );
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]).unwrap(), head);
}

#[test]
fn decision_unblock_recovers_the_interrupted_fix_phase_and_preserves_dirty_work() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    std::fs::write(worker.join("pending-fix.txt"), "retained correction").unwrap();
    let head = git(&worker, &["rev-parse", "HEAD"]).unwrap();
    task.task_runtime.current_phase = Some("review".into());
    task.task_runtime.set_last_error_details(
        "E903",
        "decisions",
        "DM_PENDING: device evidence required",
    );
    task.task_runtime
        .extra
        .insert("decision_wait".into(), serde_json::json!("device"));
    task.task_runtime.extra.insert(
        "decision_context".into(),
        serde_json::json!({"phase":"fix"}),
    );
    task.task_runtime.extra.insert(
        "suspended_phase".into(),
        serde_json::json!({"phase":"fix","decision":"device","outcome":"not_accepted"}),
    );
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    db.save_snapshot(&snapshot).unwrap();
    let cfg = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    crate::service::coordinator_workflow::coordinator_unblock_task(
        &paths,
        Some(&cfg),
        &Default::default(),
        "ROOT",
        "Resume retained correction; native decision checks still apply",
    )
    .unwrap();
    let registry = db.load_snapshot().unwrap().registry;
    let task = registry.find_task("ROOT").unwrap();
    assert_eq!(task.state, "changes_requested");
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("fix"));
    assert!(task
        .task_runtime
        .extra
        .contains_key("suspended_fix_review_required"));
    assert!(task
        .task_runtime
        .extra
        .contains_key("previous_suspended_phase"));
    assert!(!task.task_runtime.extra.contains_key("suspended_phase"));
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(
        std::fs::read_to_string(worker.join("pending-fix.txt")).unwrap(),
        "retained correction"
    );
}

#[test]
fn legacy_missing_result_unblock_reattaches_only_the_proven_worker_and_keeps_dirty_work() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    std::fs::write(
        root.join("prd.json"),
        serde_json::json!({"tasks":[{"id":"ROOT","title":"Keep work"}]}).to_string(),
    )
    .unwrap();
    crate::coordinator::helpers::write_worktree_prd_for_task(
        &root.join("prd.json"),
        "ROOT",
        &worker,
    )
    .unwrap();
    std::fs::write(worker.join(".macc/worktree.json"), serde_json::json!({"id":"worker-01","slug":"worker-01","tool":"fake","base":"main","branch":"ai/fake/worker-01"}).to_string()).unwrap();
    std::fs::write(worker.join("new.txt"), "uncommitted implementation").unwrap();
    let head = git(&worker, &["rev-parse", "HEAD"]).unwrap();
    task.task_runtime.last_worktree_path = task.worktree_path().map(str::to_string);
    task.task_runtime.last_branch = task.branch().map(str::to_string);
    task.task_runtime.last_session_tool = Some("fake".into());
    task.task_runtime.extra.insert(
        "decision_context".into(),
        serde_json::json!({"phase":"dev"}),
    );
    task.task_runtime.set_last_error_details(
        "E906",
        "coordinator",
        "Missing explicit MACC_TASK_RESULT; exit status and Git changes cannot prove delivery",
    );
    task.worktree = None;
    task.tool = None;
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    db.save_snapshot(&snapshot).unwrap();
    let cfg = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        prd_file: Some("prd.json".into()),
        ..Default::default()
    };
    // A reused branch must never be adopted, even if its old path still exists.
    git(&worker, &["branch", "-m", "ai/fake/reassigned"]).unwrap();
    assert!(
        crate::service::coordinator_workflow::coordinator_unblock_task(
            &paths,
            Some(&cfg),
            &Default::default(),
            "ROOT",
            "Updated parser"
        )
        .is_err()
    );
    assert_eq!(
        db.load_snapshot().unwrap().registry.tasks[0].state,
        "blocked"
    );
    assert!(db.load_snapshot().unwrap().registry.tasks[0]
        .worktree
        .is_none());
    git(&worker, &["branch", "-m", "ai/fake/worker-01"]).unwrap();
    crate::service::coordinator_workflow::coordinator_unblock_task(
        &paths,
        Some(&cfg),
        &Default::default(),
        "ROOT",
        "Updated parser",
    )
    .unwrap();
    let registry = db.load_snapshot().unwrap().registry;
    let task = registry.find_task("ROOT").unwrap();
    assert_eq!(task.state, "todo");
    assert_eq!(task.worktree_path(), Some(worker.to_str().unwrap()));
    assert_eq!(task.tool.as_deref(), Some("fake"));
    assert!(task.task_runtime.completion_kind.is_none());
    assert_eq!(
        std::fs::read_to_string(worker.join("new.txt")).unwrap(),
        "uncommitted implementation"
    );
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]).unwrap(), head);
    assert!(git(&worker, &["status", "--porcelain"])
        .unwrap()
        .contains("?? new.txt"));
    assert!(task.task_runtime.extra.contains_key(RESUME_KEY));
}

#[test]
fn dirty_worker_unblock_survives_real_startup_sweep_and_is_dispatchable_with_zero_retry_budget() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    std::fs::write(
        worker.join("source.txt"),
        "worker change\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    git(&worker, &["add", "source.txt"]).unwrap();
    std::fs::write(
        worker.join("source.txt"),
        "worker change\ntwo\nthree\nfour\nfive\nsix\nunstaged change\n",
    )
    .unwrap();
    std::fs::write(worker.join("new.txt"), "untracked implementation\n").unwrap();
    std::fs::write(root.join("prerequisite.txt"), "fixed\n").unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "fix prerequisite"]).unwrap();
    let paths = ProjectPaths::from_root(root);
    task.task_runtime.retries = Some(99);
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    db.save_snapshot(&snapshot).unwrap();
    let cfg = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    crate::service::coordinator_workflow::coordinator_unblock_task(
        &paths,
        Some(&cfg),
        &Default::default(),
        "ROOT",
        "prerequisite fixed",
    )
    .unwrap();
    let sweep = crate::coordinator::state_runtime::execute_startup_recovery_sweep(
        root, "main", false, None,
    )
    .unwrap();
    assert!(!sweep
        .iter()
        .any(|entry| entry.classification == "parked_unschedulable_with_changes"));
    let registry = db.load_snapshot().unwrap().registry;
    let selector = crate::coordinator::task_selector::TaskSelectorConfig {
        enabled_tools: vec!["fake".into()],
        default_tool: "fake".into(),
        default_base_branch: "main".into(),
        max_same_worktree_retries: 0,
        ..Default::default()
    };
    let selected =
        crate::coordinator::task_selector::select_next_ready_task_typed(&registry, &selector)
            .unwrap();
    assert_eq!(
        selected.resume_worktree.unwrap().branch,
        "ai/fake/worker-01"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("prerequisite.txt")).unwrap(),
        "fixed\n"
    );
    assert!(std::fs::read_to_string(worker.join("source.txt"))
        .unwrap()
        .contains("unstaged change"));
    assert_eq!(
        std::fs::read_to_string(worker.join("new.txt")).unwrap(),
        "untracked implementation\n"
    );
    assert!(!git(&worker, &["status", "--porcelain"]).unwrap().is_empty());
    assert_eq!(
        git(&worker, &["branch", "--show-current"]).unwrap(),
        "ai/fake/worker-01"
    );
    let backups = git(
        root,
        &["for-each-ref", "--format=%(refname)", "refs/macc/recovery"],
    )
    .unwrap();
    assert_eq!(backups.lines().count(), 2);
    assert!(!git(root, &["log", "--format=%B", "main"])
        .unwrap()
        .contains("[macc:task"));
    let mut value = registry.to_value().unwrap();
    crate::coordinator::engine::apply_dispatch_claim_in_registry(
        &mut value,
        &crate::coordinator::engine::DispatchClaimUpdate {
            task_id: "ROOT".into(),
            tool: "fake".into(),
            worktree_path: worker.to_string_lossy().into(),
            branch: "ai/fake/worker-01".into(),
            base_branch: "main".into(),
            last_commit: git(&worker, &["rev-parse", "HEAD"]).unwrap(),
            session_id: "claim".into(),
            active_session_id: None,
            pid: None,
            phase: "dev".into(),
            now: "2026-10-19T16:00:00Z".into(),
            run_id: "new".into(),
            coordinator_epoch: 2,
        },
    )
    .unwrap();
    let claimed = crate::coordinator::model::TaskRegistry::from_value(&value).unwrap();
    assert!(!claimed.tasks[0].task_runtime.extra.contains_key(RESUME_KEY));
}

#[test]
fn conflicting_repair_preserves_staged_unstaged_untracked_and_head() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    std::fs::write(worker.join("prerequisite.txt"), "worker staged\n").unwrap();
    git(&worker, &["add", "."]).unwrap();
    std::fs::write(worker.join("prerequisite.txt"), "worker unstaged\n").unwrap();
    std::fs::write(worker.join("untracked.txt"), "new\n").unwrap();
    let head = git(&worker, &["rev-parse", "HEAD"]).unwrap();
    let index = git(&worker, &["write-tree"]).unwrap();
    let content = crate::git::worktree_content_tree(&worker).unwrap();
    std::fs::write(root.join("prerequisite.txt"), "repair\n").unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "repair"]).unwrap();
    let error = reconcile(root, &task, "main").unwrap_err().to_string();
    assert!(error.contains("conflicts with retained task"), "{error}");
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(git(&worker, &["write-tree"]).unwrap(), index);
    assert_eq!(crate::git::worktree_content_tree(&worker).unwrap(), content);
    assert!(error.contains("refs/macc/recovery/"));
}

#[test]
fn already_integrated_untracked_file_and_new_prerequisite_do_not_require_starting_over() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    for p in [root, worker.as_path()] {
        std::fs::write(p.join("implementation.txt"), "same implementation\n").unwrap();
    }
    std::fs::write(root.join("prerequisite.txt"), "fixed\n").unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "previous combined repair"]).unwrap();
    reconcile(root, &task, "main").unwrap();
    assert_eq!(
        std::fs::read_to_string(worker.join("implementation.txt")).unwrap(),
        "same implementation\n"
    );
    assert!(git(&worker, &["status", "--porcelain"]).unwrap().is_empty());
}

#[test]
fn nonoverlapping_edits_in_same_file_are_three_way_merged() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    std::fs::write(
        worker.join("source.txt"),
        "worker\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    std::fs::write(
        root.join("source.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nrepair\n",
    )
    .unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "repair"]).unwrap();
    reconcile(root, &task, "main").unwrap();
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "worker\ntwo\nthree\nfour\nfive\nsix\nrepair\n"
    );
}

#[test]
fn ignored_local_file_cannot_be_overwritten_by_new_tracked_prerequisite() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(worker.join("local.cache"), "private local content\n").unwrap();
    std::fs::write(root.join("local.cache"), "tracked repair\n").unwrap();
    git(root, &["add", "-f", "local.cache"]).unwrap();
    git(root, &["commit", "-qm", "repair"]).unwrap();
    let head = git(worker, &["rev-parse", "HEAD"]).unwrap();
    assert!(reconcile(root, &task, "main")
        .unwrap_err()
        .to_string()
        .contains("overlaps ignored local files"));
    assert_eq!(
        std::fs::read_to_string(worker.join("local.cache")).unwrap(),
        "private local content\n"
    );
    assert_eq!(git(worker, &["rev-parse", "HEAD"]).unwrap(), head);
}

#[test]
fn divergent_worker_commits_remain_ancestors_after_prerequisite_handoff() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(worker.join("committed.txt"), "WIP committed earlier\n").unwrap();
    git(worker, &["add", "."]).unwrap();
    git(worker, &["commit", "-qm", "wip: existing implementation"]).unwrap();
    let previous = git(worker, &["rev-parse", "HEAD"]).unwrap();
    std::fs::write(worker.join("pending.txt"), "unfinished\n").unwrap();
    std::fs::write(root.join("prerequisite.txt"), "fixed\n").unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "repair"]).unwrap();
    reconcile(root, &task, "main").unwrap();
    git(worker, &["merge-base", "--is-ancestor", &previous, "HEAD"]).unwrap();
    assert!(git(worker, &["status", "--porcelain"])
        .unwrap()
        .contains("pending.txt"));
    assert_eq!(
        std::fs::read_to_string(worker.join("committed.txt")).unwrap(),
        "WIP committed earlier\n"
    );
}

#[test]
fn unchanged_reference_still_pins_pending_content_and_index() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(
        worker.join("pending.txt"),
        "work before runner-only repair\n",
    )
    .unwrap();
    let content = crate::git::worktree_content_tree(worker).unwrap();
    let head = git(worker, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(reconcile(root, &task, "main").unwrap(), head);
    assert_eq!(crate::git::worktree_content_tree(worker).unwrap(), content);
    assert_eq!(
        git(
            root,
            &["for-each-ref", "--format=%(refname)", "refs/macc/recovery/"]
        )
        .unwrap()
        .lines()
        .count(),
        2
    );
}

#[tokio::test]
async fn overlay_merges_disjoint_hunks_and_preserves_index_and_untracked_work() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(
        worker.join("source.txt"),
        "worker\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    git(worker, &["add", "source.txt"]).unwrap();
    let index = git(worker, &["write-tree"]).unwrap();
    std::fs::write(worker.join("proof.txt"), "retained").unwrap();
    std::fs::write(
        root.join("source.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nrepair\n",
    )
    .unwrap();
    git(root, &["add", "source.txt"]).unwrap();
    let patch = Overlay::preview(&task, root, None).await.unwrap();
    let temp = tempfile::tempdir().unwrap();
    patch.checkout(root, temp.path()).unwrap();
    assert_eq!(
        crate::git::worktree_content_tree(temp.path()).unwrap(),
        patch.tree()
    );
    assert_eq!(
        git(temp.path(), &["diff", "--cached", "--name-only"]).unwrap(),
        "source.txt"
    );
    std::fs::write(worker.join("proof.txt"), "changed").unwrap();
    assert!(patch.apply(root, &task, "main").is_err());
    std::fs::write(worker.join("proof.txt"), "retained").unwrap();
    patch.apply(root, &task, "main").unwrap();
    assert_eq!(git(worker, &["write-tree"]).unwrap(), index);
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "worker\ntwo\nthree\nfour\nfive\nsix\nrepair\n"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("proof.txt")).unwrap(),
        "retained"
    );
    assert!(patch.apply(root, &task, "main").is_err());
}

#[tokio::test]
async fn overlay_conflict_does_not_change_worker() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(worker.join("source.txt"), "local").unwrap();
    std::fs::write(root.join("source.txt"), "other").unwrap();
    git(root, &["add", "source.txt"]).unwrap();
    assert!(Overlay::preview(&task, root, None).await.is_err());
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "local"
    );
}

#[tokio::test]
async fn advanced_reference_and_both_repairs_are_checked_together_before_handoff() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(
        worker.join("source.txt"),
        "worker\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    git(worker, &["add", "source.txt"]).unwrap();
    std::fs::write(worker.join("proof.txt"), "retained").unwrap();
    std::fs::write(root.join("prerequisite.txt"), "new base").unwrap();
    git(root, &["commit", "-am", "reference advanced"]).unwrap();
    std::fs::write(
        root.join("source.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nrepair\n",
    )
    .unwrap();
    git(root, &["add", "source.txt"]).unwrap();
    let patch = Overlay::preview(&task, root, None).await.unwrap();
    let temp = tempfile::tempdir().unwrap();
    patch.checkout(root, temp.path()).unwrap();
    assert_eq!(
        git(temp.path(), &["show", ":prerequisite.txt"]).unwrap(),
        "new base"
    );
    assert_eq!(
        git(temp.path(), &["show", ":source.txt"]).unwrap(),
        "worker\ntwo\nthree\nfour\nfive\nsix\nrepair"
    );
    assert_eq!(
        git(worker, &["show", "HEAD:prerequisite.txt"]).unwrap(),
        "broken"
    );
    patch.apply(root, &task, "main").unwrap();
    assert_eq!(
        git(worker, &["show", ":prerequisite.txt"]).unwrap(),
        "new base"
    );
    assert_eq!(
        git(worker, &["show", ":source.txt"]).unwrap(),
        "worker\ntwo\nthree\nfour\nfive\nsix\nseven"
    );
    assert_eq!(
        git(worker, &["show", &format!("{}:proof.txt", patch.backup())]).unwrap(),
        "retained"
    );
    assert_eq!(
        crate::git::worktree_content_tree(worker).unwrap(),
        patch.tree()
    );
}

struct Resolve(bool);
#[async_trait::async_trait]
impl ConflictResolver for Resolve {
    async fn resolve(&self, path: &Path, stage: &str, paths: &[String]) -> Result<()> {
        assert_eq!(stage, "handoff");
        assert_eq!(paths, ["source.txt"]);
        assert!(std::fs::read_to_string(path.join("source.txt"))
            .unwrap()
            .contains("<<<<<<<"));
        std::fs::write(path.join("source.txt"), "combined").unwrap();
        if self.0 {
            std::fs::write(path.join("unrelated"), "bad").unwrap();
        }
        Ok(())
    }
}

#[tokio::test]
async fn only_scoped_resolution_can_reach_worker() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    std::fs::write(worker.join("source.txt"), "local").unwrap();
    std::fs::write(root.join("source.txt"), "other").unwrap();
    git(root, &["add", "source.txt"]).unwrap();
    assert!(Overlay::preview(&task, root, Some(&Resolve(true)))
        .await
        .is_err());
    let patch = Overlay::preview(&task, root, Some(&Resolve(false)))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "local"
    );
    patch.apply(root, &task, "main").unwrap();
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "combined"
    );
}

#[test]
fn cached_legacy_checkout_lock_does_not_suppress_identical_retry() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    let lock = worker.join(".macc/repair-checkout-index.lock");
    std::fs::write(&lock, "foreign").unwrap();
    std::fs::write(root.join("new.txt"), "new").unwrap();
    git(root, &["add", "new.txt"]).unwrap();
    git(root, &["commit", "-qm", "advance main"]).unwrap();
    let inputs = reconcile_inputs(root, &task, "main").unwrap();
    let msg = format!(
        "Task reconciliation checkout refused: fatal: Unable to create '{}': File exists",
        lock.display()
    );
    let rt = &mut task.task_runtime;
    rt.set_last_error_details("E901", "worktree_ownership", &msg);
    rt.extra.insert(
        "retained_reconciliation_error".into(),
        serde_json::json!(msg),
    );
    rt.extra.insert(
        "retained_reconciliation_inputs".into(),
        serde_json::json!(inputs),
    );
    let base =
        crate::coordinator::retained_reconciliation::reconcile(root, &mut task, "main", None, true);
    assert_eq!(
        base,
        Some(git(root, &["rev-parse", "HEAD"]).unwrap()),
        "{:?}",
        task.task_runtime
    );
    assert!(!task
        .task_runtime
        .extra
        .contains_key("retained_reconciliation_error"));
    assert_eq!(
        std::fs::read_to_string(worker.join("new.txt")).unwrap(),
        "new"
    );
    assert_eq!(std::fs::read_to_string(lock).unwrap(), "foreign");
}

#[test]
fn unavailable_reference_is_bounded_without_spending_checkpoint_attempts() {
    use crate::coordinator::retained_reconciliation as retained;
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    for count in [1, 2, 3, 3] {
        assert!(retained::reconcile(root, &mut task, "missing", None, false).is_none());
        assert_eq!(
            task.task_runtime.extra["retained_reconciliation_attempts"],
            count
        );
        assert!(!task
            .task_runtime
            .extra
            .contains_key("context_refresh_attempts"));
    }
    git(root, &["branch", "missing", "HEAD"]).unwrap();
    assert!(retained::reconcile(root, &mut task, "missing", None, false).is_some());
    assert!(!task
        .task_runtime
        .extra
        .contains_key("retained_reconciliation_attempts"));
}

#[test]
fn unchanged_refusal_is_cached_only_for_the_same_worker_binding() {
    use crate::coordinator::retained_reconciliation as retained;
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let branch = task.branch().unwrap().to_string();
    task.ensure_worktree().branch = Some("ai/wrong".into());
    assert!(retained::reconcile(root, &mut task, "main", None, true).is_none());
    assert!(retained::cached_failure(root, &task, "main", None));
    let stopped = task.clone();
    assert!(retained::reconcile(root, &mut task, "main", None, true).is_none());
    assert_eq!(task, stopped);
    assert_eq!(
        task.task_runtime.extra["retained_reconciliation_attempts"],
        1
    );
    task.ensure_worktree().branch = Some(branch);
    assert!(!retained::cached_failure(root, &task, "main", None));
    assert!(retained::reconcile(root, &mut task, "main", None, true).is_some());
    assert!(!task
        .task_runtime
        .extra
        .contains_key("retained_reconciliation_inputs"));
}

struct CombineLog;

#[async_trait::async_trait]
impl ConflictResolver for CombineLog {
    async fn resolve(&self, checkout: &Path, stage: &str, conflicts: &[String]) -> Result<()> {
        assert_eq!(stage, "worker-history");
        assert_eq!(conflicts, ["CHANGELOG.md"]);
        let log = checkout.join("CHANGELOG.md");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("worker") && text.contains("supervisor"));
        std::fs::write(log, "supervisor\nworker\nold\n").unwrap();
        Ok(())
    }
}

fn published_fixture() -> (tempfile::TempDir, Task, String, Vec<String>) {
    let (tmp, t) = fixture();
    let w = Path::new(t.worktree_path().unwrap());
    std::fs::write(w.join("CHANGELOG.md"), "worker\nold\n").unwrap();
    std::fs::write(
        w.join("source.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nworker\n",
    )
    .unwrap();
    git(w, &["add", "."]).unwrap();
    git(w, &["commit", "-qm", "delivery"]).unwrap();
    std::fs::write(w.join("pending.txt"), "staged").unwrap();
    git(w, &["add", "pending.txt"]).unwrap();
    std::fs::write(w.join("pending.txt"), "unfinished").unwrap();
    let root = tmp.path();
    std::fs::write(root.join("CHANGELOG.md"), "supervisor\nold\n").unwrap();
    std::fs::write(
        root.join("source.txt"),
        "supervisor\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )
    .unwrap();
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-qm", "prerequisite"]).unwrap();
    let repair = git(root, &["rev-parse", "HEAD"]).unwrap();
    (
        tmp,
        t,
        repair,
        vec!["CHANGELOG.md".into(), "source.txt".into()],
    )
}

#[tokio::test]
async fn published_repair_preserves_both_sides_and_binds_the_combined_files() {
    let (tmp, mut t, repair, paths) = published_fixture();
    let root = tmp.path();
    let w = std::path::PathBuf::from(t.worktree_path().unwrap());
    let original = git(&w, &["rev-parse", "HEAD"]).unwrap();
    let preview = Published::preview(root, &mut t, "main", &repair, &paths, Some(&CombineLog))
        .await
        .unwrap();
    assert!(preview.needs_validation());
    let check = tempfile::tempdir().unwrap();
    preview.checkout(root, check.path()).unwrap();
    assert_eq!(git(&w, &["rev-parse", "HEAD"]).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(check.path().join("CHANGELOG.md")).unwrap(),
        "supervisor\nworker\nold\n"
    );
    let binding = preview.install(root, &t, "main").unwrap();
    assert_eq!(git(root, &["rev-parse", "HEAD"]).unwrap(), repair);
    assert_eq!(git(&w, &["rev-parse", "HEAD^1"]).unwrap(), original);
    assert_eq!(git(&w, &["rev-parse", "HEAD^2"]).unwrap(), repair);
    assert_eq!(git(&w, &["show", ":pending.txt"]).unwrap(), "staged");
    assert_eq!(
        std::fs::read_to_string(w.join("pending.txt")).unwrap(),
        "unfinished"
    );
    assert_eq!(
        git(&w, &["show", "HEAD:source.txt"]).unwrap(),
        "supervisor\ntwo\nthree\nfour\nfive\nsix\nworker"
    );
    binding.verify_worker(&w).unwrap();
    assert!(binding.verify_files(&w, "HEAD").is_err());
    // Crash window: the registry has not received the binding yet.
    let interrupted = Published::preview(root, &mut t, "main", &repair, &paths, None)
        .await
        .unwrap();
    assert_eq!(interrupted.binding(), &binding);
    t.ensure_runtime().extra.insert(
        CANDIDATE_KEY.into(),
        serde_json::to_value(&binding).unwrap(),
    );
    let replay = Published::preview(root, &mut t, "main", &repair, &paths, None)
        .await
        .unwrap();
    assert!(!replay.needs_validation());
    assert_eq!(replay.install(root, &t, "main").unwrap(), binding);
    std::fs::write(w.join("source.txt"), "drift").unwrap();
    assert!(binding.verify_worker(&w).is_err());
    assert!(
        Published::preview(root, &mut t, "main", &repair, &paths, None)
            .await
            .is_err()
    );
    git(&w, &["add", "source.txt"]).unwrap();
    git(
        &w,
        &["restore", "--source=HEAD", "--worktree", "source.txt"],
    )
    .unwrap();
    assert!(binding.verify_worker(&w).is_err());
}

#[tokio::test]
async fn published_repair_refuses_unresolved_conflicts_and_late_edits() {
    let (tmp, mut t, repair, paths) = published_fixture();
    let root = tmp.path();
    let w = std::path::PathBuf::from(t.worktree_path().unwrap());
    let original = git(&w, &["rev-parse", "HEAD"]).unwrap();
    assert!(
        Published::preview(root, &mut t, "main", &repair, &paths, None)
            .await
            .is_err()
    );
    let preview = Published::preview(root, &mut t, "main", &repair, &paths, Some(&CombineLog))
        .await
        .unwrap();
    std::fs::write(w.join("pending.txt"), "late edit").unwrap();
    assert!(preview.install(root, &t, "main").is_err());
    assert_eq!(git(&w, &["rev-parse", "HEAD"]).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(w.join("pending.txt")).unwrap(),
        "late edit"
    );
}

#[tokio::test]
async fn published_clean_merge_checks_staged_and_unstaged_edits_to_the_same_path() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    let file = worker.join("source.txt");
    let original = std::fs::read_to_string(&file).unwrap();
    let staged = original.replace("six", "staged");
    let dirty = staged.replace("seven", "unfinished");
    std::fs::write(&file, &staged).unwrap();
    git(&worker, &["add", "source.txt"]).unwrap();
    std::fs::write(&file, &dirty).unwrap();
    std::fs::write(
        root.join("source.txt"),
        original.replace("one", "published"),
    )
    .unwrap();
    git(root, &["commit", "-qam", "prerequisite"]).unwrap();
    let candidate = crate::git::head_commit(root).unwrap();
    let paths = ["source.txt".to_string()];
    let preview = Published::preview(root, &mut task, "main", &candidate, &paths, None)
        .await
        .unwrap();
    assert!(preview.needs_validation());
    let binding = preview.install(root, &task, "main").unwrap();
    binding.verify_worker(&worker).unwrap();
    assert_eq!(
        git(&worker, &["show", ":source.txt"]).unwrap(),
        staged.replace("one", "published").trim()
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        dirty.replace("one", "published")
    );
}

#[tokio::test]
async fn published_resolution_cannot_take_one_side_or_follow_a_moving_reference() {
    struct TakeReference;
    #[async_trait::async_trait]
    impl ConflictResolver for TakeReference {
        fn require_combined_resolution(&self) -> bool {
            true
        }
        async fn resolve(&self, dest: &Path, _: &str, _: &[String]) -> Result<()> {
            std::fs::write(dest.join("CHANGELOG.md"), "supervisor\nold\n").unwrap();
            Ok(())
        }
    }
    let (tmp, mut task, candidate, paths) = published_fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    let head = crate::git::head_commit(&worker).unwrap();
    assert!(Published::preview(
        root,
        &mut task,
        "main",
        &candidate,
        &paths,
        Some(&TakeReference)
    )
    .await
    .is_err());
    let preview = Published::preview(
        root,
        &mut task,
        "main",
        &candidate,
        &paths,
        Some(&CombineLog),
    )
    .await
    .unwrap();
    git(root, &["commit", "--allow-empty", "-qm", "reference moved"]).unwrap();
    assert!(preview.install(root, &task, "main").is_err());
    assert_eq!(crate::git::head_commit(&worker).unwrap(), head);
    assert_eq!(
        git(&worker, &["show", ":CHANGELOG.md"]).unwrap(),
        "worker\nold"
    );
}

#[tokio::test]
async fn retained_fix_uses_worker_input_and_resumes_without_finishing_review() {
    let (tmp, mut task) = fixture();
    let root = tmp.path();
    let worker = std::path::PathBuf::from(task.worktree_path().unwrap());
    let rt = &mut task.task_runtime;
    rt.current_phase = Some("fix".into());
    rt.last_error_code = Some("E903".into());
    rt.last_error_origin = Some("precondition".into());
    rt.completion_kind = Some("precondition_unmet".into());
    rt.unmet_preconditions = vec!["E903: missing response rule".into()];
    rt.claim_id = Some("claim".into());
    std::fs::write(worker.join("source.txt"), "worker implementation").unwrap();
    git(&worker, &["commit", "-am", "worker"]).unwrap();
    std::fs::write(worker.join("source.txt"), "staged").unwrap();
    git(&worker, &["add", "source.txt"]).unwrap();
    let index = git(&worker, &["write-tree"]).unwrap();
    std::fs::write(worker.join("source.txt"), "unfinished correction").unwrap();
    std::fs::write(worker.join("untracked.txt"), "evidence").unwrap();
    let paths = ProjectPaths::from_root(root);
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    db.save_snapshot(&snapshot).unwrap();
    let task = db.load_snapshot().unwrap().registry.tasks.remove(0);
    let tmp2 = tempfile::tempdir().unwrap();
    let dest = tmp2.path();
    let target = git(root, &["rev-parse", "HEAD"]).unwrap();
    let mut patch = Overlay::isolate(root, &task, &target, dest).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dest.join("source.txt")).unwrap(),
        "unfinished correction"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("untracked.txt")).unwrap(),
        "evidence"
    );
    assert!(patch.capture_correction(root, dest).is_err());
    std::fs::write(dest.join("source.txt"), "corrected").unwrap();
    git(dest, &["add", "source.txt"]).unwrap();
    patch.capture_correction(root, dest).unwrap();
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "unfinished correction"
    );
    let cfg = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    crate::service::coordinator_workflow::resume_worker_patch(&paths, Some(&cfg), &task, &patch)
        .unwrap();
    let resumed = db.load_snapshot().unwrap().registry.tasks.remove(0);
    assert_eq!(resumed.state, "changes_requested");
    assert_eq!(resumed.current_phase(), "fix");
    assert_eq!(resumed.task_runtime.claim_id, task.task_runtime.claim_id);
    assert_eq!(resumed.worktree_path(), task.worktree_path());
    assert_eq!(git(&worker, &["write-tree"]).unwrap(), index);
    assert_eq!(
        std::fs::read_to_string(worker.join("source.txt")).unwrap(),
        "corrected"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]).unwrap(), target);
}

#[path = "repair_handoff/journal_tests.rs"]
mod journal_tests;
