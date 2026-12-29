use super::*;

fn publish(root: &Path) -> String {
    std::fs::write(root.join("new.txt"), "published").unwrap();
    git(root, &["add", "new.txt", "prd.json"]);
    git(root, &["commit", "-qm", "Published source and contract"]);
    git(root, &["rev-parse", "HEAD"])
}

fn retained(worker: &Path) {
    assert_eq!(
        git(worker, &["show", ":code.txt"]),
        "staged retained correction"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("code.txt")).unwrap(),
        "unfinished retained correction"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("evidence.txt")).unwrap(),
        "retained untracked evidence"
    );
}

#[cfg(unix)]
#[test]
fn sync_recovers_from_status_143_without_reusing_or_deleting_the_lock() {
    const CHILD: &str = "MACC_TEST_PRIVATE_CHECKOUT_INTERRUPT";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = Path::new(&root);
        sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
        return;
    }
    let f = approved();
    let root = f.root.path();
    let original = git(&f.worker, &["rev-parse", "HEAD"]);
    let target = publish(root);
    let initial = f.rows();
    let bin = tempfile::tempdir().unwrap();
    let trace = bin.path().join("interrupted-index");
    sync_with_git(
        root,
        CHILD,
        &trace,
        r#"#!/bin/sh
case "$GIT_INDEX_FILE" in
    */macc-repair-checkout-*/index)
        if [ "$1" = read-tree ] && [ "$2" = -m ]; then
            printf '%s' "$GIT_INDEX_FILE.lock" > "$LOCK_TRACE"
            printf 'foreign' > "$GIT_INDEX_FILE.lock"
            exit 143
        fi ;;
esac
export PATH="$ORIGINAL_PATH"
exec git "$@"
"#,
    );
    let lock = std::fs::read_to_string(trace).unwrap();
    assert_ne!(
        initial,
        f.rows(),
        "the contract checkpoint must already be published"
    );
    let snapshot = f.storage().load_snapshot().unwrap();
    let rt = &snapshot.registry.find_task("A").unwrap().task_runtime;
    assert_eq!(
        rt.last_error_origin.as_deref(),
        Some("retained_checkout"),
        "{rt:?}"
    );
    assert!(rt.last_error_message.as_deref().unwrap().contains("143"));
    assert!(!rt.extra.contains_key("context_refresh_attempts"));
    assert!(!rt.extra.contains_key("retained_reconciliation_inputs"));
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), original);
    retained(&f.worker);
    dm::check_applied_response_launch(root).unwrap();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo", "{:?}", task.task_runtime);
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), target);
    retained(&f.worker);
    assert_eq!(std::fs::read_to_string(lock).unwrap(), "foreign");
}

#[test]
fn replay_finishes_only_the_missing_files_before_index_and_branch_publication() {
    let f = approved();
    let root = f.root.path();
    ensure_decision_context_ready(root, "A").unwrap();
    let mut task = f.storage().load_snapshot().unwrap().registry.tasks[0].clone();
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("resolved"));
    let old = git(&f.worker, &["rev-parse", "HEAD"]);
    let original_index = git(&f.worker, &["write-tree"]);
    let target = publish(root);
    crate::coordinator::repair_handoff::reconcile(root, &task, "main").unwrap();
    // Simulate process loss with prd.json written but new.txt not yet written.
    git(&f.worker, &["update-ref", "HEAD", &old, &target]);
    git(&f.worker, &["read-tree", &original_index]);
    std::fs::remove_file(f.worker.join("new.txt")).unwrap();
    std::fs::write(f.worker.join("evidence.txt"), "third version").unwrap();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    assert!(!f.worker.join("new.txt").exists());
    std::fs::write(f.worker.join("evidence.txt"), "retained untracked evidence").unwrap();
    preview_decision_context(root, "A").unwrap();
    assert!(!f.worker.join("new.txt").exists());
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), old);
    ensure_decision_context_ready(root, "A").unwrap();
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), target);
    assert_eq!(
        std::fs::read_to_string(f.worker.join("new.txt")).unwrap(),
        "published"
    );
    retained(&f.worker);
}

#[test]
fn native_sync_clears_inherited_e902_before_first_save_but_keeps_dispatch_order() {
    use crate::coordinator::task_selector::{
        reconcile_task_blocks, select_next_ready_task_typed, TaskSelectorConfig,
    };
    let mut f = Fixture::with_candidate(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&keep_question()),
        |graph| {
            graph["tasks"].as_array_mut().unwrap().extend([
                json!({"id":"VERIFY", "dependencies":["A"]}),
                json!({"id":"FINAL", "dependencies":["VERIFY"]}),
            ]);
        },
        |_, _| {},
    );
    f.propose_replan();
    f.approve();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let registry = &mut snapshot.registry;
    for (id, dependency) in [("VERIFY", "A"), ("FINAL", "VERIFY")] {
        registry.tasks.push(crate::coordinator::model::Task {
            id: id.into(),
            dependencies: vec![dependency.into()],
            state: "todo".into(),
            ..Default::default()
        });
    }
    reconcile_task_blocks(registry, "before");
    for id in ["VERIFY", "FINAL"] {
        let rt = &registry.find_task(id).unwrap().task_runtime;
        assert_eq!(rt.last_error_code.as_deref(), Some("E905"));
        assert!(rt.last_error.as_deref().unwrap().contains("E902"));
    }
    f.storage().save_snapshot(&snapshot).unwrap();

    let root = f.root.path();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let mut saved = f.storage().load_snapshot().unwrap().registry;
    assert_eq!(saved.find_task("A").unwrap().state, "todo");
    for id in ["VERIFY", "FINAL"] {
        let task = saved.find_task(id).unwrap();
        assert_eq!(task.state, "todo");
        let rt = &task.task_runtime;
        assert!(rt.last_error_code.is_none() && rt.last_error.is_none());
        assert!(rt.last_error_origin.is_none() && rt.last_error_message.is_none());
        assert!(!rt.extra.contains_key("blocked_dependency_path"));
    }
    // Clearing an inherited diagnostic does not deliver the prerequisite.
    let config = TaskSelectorConfig {
        default_tool: "local".into(),
        enabled_tools: vec!["local".into()],
        ..Default::default()
    };
    saved.find_task_mut("B").unwrap().state = "merged".into();
    assert!(select_next_ready_task_typed(&saved, &config).is_none_or(|task| task.id == "A"));
    saved.find_task_mut("A").unwrap().state = "in_progress".into();
    assert!(select_next_ready_task_typed(&saved, &config).is_none());
    saved.find_task_mut("A").unwrap().state = "merged".into();
    assert_eq!(
        select_next_ready_task_typed(&saved, &config).unwrap().id,
        "VERIFY"
    );
    saved.find_task_mut("VERIFY").unwrap().state = "merged".into();
    assert_eq!(
        select_next_ready_task_typed(&saved, &config).unwrap().id,
        "FINAL"
    );
}

#[test]
fn live_index_lock_defers_preview_and_sync_and_updates_all_dependents_immediately() {
    use crate::coordinator::{model::Task, task_selector::reconcile_task_blocks};
    let f = approved();
    let root = f.root.path();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let registry = &mut snapshot.registry;
    registry.tasks.push(Task {
        id: "B".into(),
        dependencies: vec!["A".into()],
        state: "todo".into(),
        ..Task::default()
    });
    reconcile_task_blocks(registry, "before");
    let reason = |reg: &crate::coordinator::model::TaskRegistry| {
        reg.find_task("B")
            .unwrap()
            .task_runtime
            .last_error_message
            .clone()
            .unwrap()
    };
    assert!(reason(registry).contains("E902"));
    let lock = std::path::PathBuf::from(git(
        &f.worker,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index.lock",
        ],
    ));
    std::fs::write(&lock, "busy").unwrap();
    let cause = preview_decision_context(root, "A").unwrap_err();
    assert!(
        crate::coordinator::repair_handoff::checkout::temporary(&cause),
        "{cause}"
    );
    dm::sync_with_blocks(root, &root.join("prd.json"), registry).unwrap();
    {
        let detail = reason(registry);
        assert!(
            detail.contains("E903") && detail.contains("index.lock") && !detail.contains("E902"),
            "{detail}"
        );
    }
    assert!(reconcile_task_blocks(registry, "again").is_empty());
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "busy");
    std::fs::remove_file(lock).unwrap(); // Release this test's own lock.
    f.storage().save_snapshot(&snapshot).unwrap();
    dm::sync_with_blocks(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
    for id in ["A", "B"] {
        let task = snapshot.registry.find_task(id).unwrap();
        assert_eq!(task.state, "todo", "{:?}", task.task_runtime);
        assert!(task.task_runtime.last_error_message.is_none());
    }
    retained(&f.worker);
}

#[test]
fn old_lock_hidden_by_a_budget_error_does_not_reset_future_genuine_failures() {
    let f = approved();
    let root = f.root.path();
    let plan = f.store.plan(&f.plan.id).unwrap();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let rt = &mut snapshot.registry.tasks[0].task_runtime;
    rt.extra
        .insert("decision_wait".into(), json!("context_refresh"));
    rt.extra.insert("context_refresh_attempts".into(), json!(3));
    rt.extra.insert(
        "context_refresh_revision".into(),
        json!([plan.id, plan.graph_version, plan.decision_epoch]),
    );
    rt.extra.insert(
        "retained_reconciliation_error".into(),
        json!("fatal: Unable to create '.macc/repair-checkout-index.lock': File exists"),
    );
    rt.set_last_error_details(
        "E903",
        "decision_context_refresh",
        "DM_STALE: native context refresh retry budget exhausted",
    );
    f.storage().save_snapshot(&snapshot).unwrap();
    std::fs::write(f.worker.join("evidence.txt"), "unreviewed change").unwrap();
    for attempt in [1, 2] {
        sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
        let snapshot = f.storage().load_snapshot().unwrap();
        let rt = &snapshot.registry.tasks[0].task_runtime;
        assert_eq!(
            rt.extra.get("context_refresh_attempts"),
            Some(&json!(attempt)),
            "{rt:?}"
        );
        assert!(!rt.extra.contains_key("retained_reconciliation_error"));
    }
}

#[test]
fn restart_between_head_and_checkpoint_requires_the_exact_handoff() {
    let f = approved();
    let root = f.root.path();
    ensure_decision_context_ready(root, "A").unwrap();
    let target = publish(root);
    let initial = f.storage().load_snapshot().unwrap();
    let mut task = initial.registry.find_task("A").unwrap().clone();
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("resolved"));
    let prior = f.rows();
    assert_eq!(
        crate::coordinator::repair_handoff::reconcile(root, &task, "main").unwrap(),
        target
    );
    // HEAD is published. Both the registry and the checkpoint still predate it.
    for _ in 0..2 {
        dm::check_applied_response_launch(root).unwrap();
        assert_eq!(prior, f.rows());
    }
    let mut other = initial.clone();
    other.registry.tasks[0].task_runtime.claim_id = Some("later-attempt".into());
    f.storage().save_snapshot(&other).unwrap();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    f.storage().save_snapshot(&initial).unwrap();
    let index = git(&f.worker, &["write-tree"]);
    git(&f.worker, &["add", "code.txt"]);
    assert!(ensure_decision_context_ready(root, "A").is_err());
    git(&f.worker, &["read-tree", &index]);
    let file = f.worker.join("evidence.txt");
    std::fs::write(&file, "unrelated edit").unwrap();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "unrelated edit");
    std::fs::write(&file, "retained untracked evidence").unwrap();
    let tree = git(&f.worker, &["rev-parse", "HEAD^{tree}"]);
    let descendant = git(
        &f.worker,
        &[
            "commit-tree",
            &tree,
            "-p",
            &target,
            "-m",
            "unrelated descendant",
        ],
    );
    git(&f.worker, &["update-ref", "HEAD", &descendant, &target]);
    assert!(ensure_decision_context_ready(root, "A").is_err());
    assert_eq!(prior, f.rows());
    git(&f.worker, &["update-ref", "HEAD", &target, &descendant]);
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    dm::check_applied_response_launch(root).unwrap();
    let final_rows = f.rows();
    assert_eq!(final_rows.len(), prior.len() + 1);
    let registry = f.storage().load_snapshot().unwrap().registry;
    let task = registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo");
    assert_eq!(task.task_runtime.extra["repair_resume"]["base"], target);
    // Clearing the wait must not make unrelated edits safe for automatic recovery.
    std::fs::write(&file, "edited after registry publication").unwrap();
    assert!(ensure_task_ready(root, "A").is_err());
    assert_eq!(final_rows, f.rows());
}

#[test]
fn verified_handoff_follows_only_the_persisted_dispatch_claim() {
    use crate::coordinator::{engine, model::TaskRegistry};
    let f = approved();
    let root = f.root.path();
    let target = publish(root);
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    let original = task.task_runtime.claim_id.clone();
    let mut registry = snapshot.registry.to_value().unwrap();
    engine::apply_dispatch_claim_in_registry(
        &mut registry,
        &engine::DispatchClaimUpdate {
            task_id: "A".into(),
            tool: "future-tool".into(),
            worktree_path: f.worker.to_string_lossy().into(),
            branch: task.branch().unwrap().into(),
            base_branch: "main".into(),
            last_commit: target,
            session_id: "resumed".into(),
            active_session_id: None,
            pid: None,
            phase: "dev".into(),
            now: "2026-10-19T16:00:00Z".into(),
            run_id: "new".into(),
            coordinator_epoch: 2,
        },
    )
    .unwrap();
    snapshot.registry = TaskRegistry::from_value(&registry).unwrap();
    f.storage().save_snapshot(&snapshot).unwrap();
    ensure_task_ready(root, "A").unwrap();
    for invalid in [original, Some("unrelated".to_owned()), None] {
        snapshot
            .registry
            .find_task_mut("A")
            .unwrap()
            .task_runtime
            .claim_id = invalid;
        f.storage().save_snapshot(&snapshot).unwrap();
        let err = ensure_task_ready(root, "A").unwrap_err().to_string();
        assert!(err.contains("retained claim"), "{err}");
    }
    retained(&f.worker);
}

#[cfg(unix)]
fn sync_with_git(root: &Path, child: &str, trace: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().unwrap();
    let shim = bin.path().join("git");
    std::fs::write(&shim, script).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_owned()).chain(std::env::split_paths(&old)),
    )
    .unwrap();
    let status = restart_process()
        .env(child, root)
        .env("LOCK_TRACE", trace)
        .env("ORIGINAL_PATH", old)
        .env("PATH", path)
        .status()
        .unwrap();
    assert!(status.success());
}
#[cfg(unix)]
#[test]
fn checkout_refusal_after_refresh_only_charges_git_and_retries_on_new_tip() {
    const CHILD: &str = "MACC_TEST_REFUSED_MERGE";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = Path::new(&root);
        sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
        return;
    }
    let f = approved();
    let root = f.root.path();
    publish(root);
    let initial = f.rows();
    let trace = root.join(".macc/refused-merge");
    sync_with_git(
        root,
        CHILD,
        &trace,
        r#"#!/bin/sh
if [ "$1" = merge-tree ]; then
    echo refused >> "$LOCK_TRACE"
    exit 128
fi
export PATH="$ORIGINAL_PATH"
exec git "$@"
"#,
    );
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), "refused\n");
    let checkpoint = f.rows();
    assert_ne!(initial, checkpoint);
    for _ in 0..4 {
        sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
        let snapshot = f.storage().load_snapshot().unwrap();
        let task = snapshot.registry.find_task("A").unwrap();
        assert_eq!(task.state, "blocked", "{:?}", task.task_runtime);
        assert_eq!(
            task.task_runtime.extra["retained_reconciliation_attempts"],
            1
        );
        assert!(!task
            .task_runtime
            .extra
            .contains_key("context_refresh_attempts"));
        assert_eq!(f.rows(), checkpoint);
    }
    git(root, &["commit", "--allow-empty", "-qm", "New target"]);
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo", "{:?}", task.task_runtime);
    assert!(!task
        .task_runtime
        .extra
        .contains_key("retained_reconciliation_attempts"));
    retained(&f.worker);
}
