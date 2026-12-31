//! A manual sync and subsequent queued run must never redispatch published tasks.
use macc_core::coordinator_storage::{CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage};
use macc_core::ProjectPaths;
use std::process::Command;
fn git(root: &std::path::Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn sync_then_startup_reconciles_next_prd_and_survives_state_clear() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".macc")).unwrap();
    std::fs::write(
        root.join(".gitignore"),
        ".macc/\nperformer.sh\nworktree.prd.json\n",
    )
    .unwrap();
    std::fs::write(root.join(".macc/macc.yaml"), "tools:\n  enabled: [codex]\nautomation:\n  coordinator:\n    reference_branch: main\n    sync_unmerged_branches: false\n    prd_files: [a.json, b.json]\n").unwrap();
    for (name, task) in [("a.json", "A"), ("b.json", "B")] {
        std::fs::write(
            root.join(name),
            format!(
                "{{\"tasks\":[{{\"id\":\"{task}\",\"title\":\"Delivered\",\"priority\":\"1\"}}]}}"
            ),
        )
        .unwrap();
    }
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "MACC Evidence Test"]);
    git(root, &["config", "user.email", "evidence@example.invalid"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Initialize project"]);
    for id in ["A", "B"] {
        git(root, &["commit", "--allow-empty", "-qm", &format!("chore: {id} - Validate delivery\n\n[macc:task {id}]\n[macc:validation true]\n[macc:result already_satisfied]\n\nEvidence: acceptance tests passed")]);
    }
    let sync = Command::new(env!("CARGO_BIN_EXE_macc"))
        .args(["--cwd", root.to_str().unwrap(), "coordinator", "sync"])
        .env("MACC_INTERNAL_INVOCATION", "1")
        .output()
        .unwrap();
    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    let config = macc_core::load_canonical_config(&root.join(".macc/macc.yaml")).unwrap();
    let env = macc_core::coordinator::types::CoordinatorEnvConfig::default();
    // Exercise the exact startup operation for the next queued PRD without
    // binding IPC: the same call runs before the engine's dispatch loop.
    macc_core::coordinator::delivery_evidence::reconcile_before_dispatch(
        root,
        &root.join("b.json"),
        config.automation.coordinator.as_ref(),
        &env,
        None,
    )
    .unwrap();
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let snapshot = db.load_snapshot().unwrap();
    assert!(snapshot.registry.tasks.iter().all(|t| t.is_merged()));
    let task = snapshot.registry.find_task("B").unwrap();
    assert!(task
        .task_runtime
        .extra
        .get("completion_commit_sha")
        .is_some());
    assert!(!snapshot
        .events
        .iter()
        .any(|e| e.event_type == "task_dispatched"));
    // Clearing transient coordinator storage must not erase Git delivery proof.
    std::fs::remove_file(&paths.root.join(".macc/state/coordinator.sqlite")).unwrap();
    macc_core::coordinator::delivery_evidence::reconcile_before_dispatch(
        root,
        &root.join("b.json"),
        config.automation.coordinator.as_ref(),
        &env,
        None,
    )
    .unwrap();
    let restored = db.load_snapshot().unwrap();
    assert!(restored.registry.find_task("B").unwrap().is_merged());
    assert_eq!(
        restored.registry.find_task("B").unwrap().task_runtime.extra["completion_commit_sha"],
        task.task_runtime.extra["completion_commit_sha"]
    );
}

#[test]
fn published_wip_is_not_delivery_after_sync_startup_or_state_clear() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".macc")).unwrap();
    std::fs::write(
        root.join(".gitignore"),
        ".macc/\nperformer.sh\nworktree.prd.json\n",
    )
    .unwrap();
    std::fs::write(root.join(".macc/macc.yaml"),"tools:\n  enabled: [codex]\nautomation:\n  coordinator:\n    reference_branch: main\n    sync_unmerged_branches: false\n    prd_file: task.json\n").unwrap();
    std::fs::write(
        root.join("task.json"),
        r#"{"tasks":[{"id":"TASK-001","title":"Finish implementation","priority":"1"}]}"#,
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "MACC Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Initialize fixture"]);
    git(
        root,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "wip: TASK-001 implementation\n\n[macc:task TASK-001]",
        ],
    );
    let output = Command::new(env!("CARGO_BIN_EXE_macc"))
        .args(["--cwd", root.to_str().unwrap(), "coordinator", "sync"])
        .env("MACC_INTERNAL_INVOCATION", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    assert!(!db
        .load_snapshot()
        .unwrap()
        .registry
        .find_task("TASK-001")
        .unwrap()
        .is_merged());
    let config = macc_core::load_canonical_config(&paths.config_path).unwrap();
    let env = macc_core::coordinator::types::CoordinatorEnvConfig::default();
    for clear in [false, true] {
        if clear {
            std::fs::remove_file(paths.root.join(".macc/state/coordinator.sqlite")).unwrap();
        }
        macc_core::coordinator::delivery_evidence::reconcile_before_dispatch(
            root,
            &root.join("task.json"),
            config.automation.coordinator.as_ref(),
            &env,
            None,
        )
        .unwrap();
        assert!(!db
            .load_snapshot()
            .unwrap()
            .registry
            .find_task("TASK-001")
            .unwrap()
            .is_merged());
    }
    git(
        root,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "feat: TASK-001 - Complete implementation\n\n[macc:task TASK-001]",
        ],
    );
    macc_core::coordinator::delivery_evidence::reconcile_before_dispatch(
        root,
        &root.join("task.json"),
        config.automation.coordinator.as_ref(),
        &env,
        None,
    )
    .unwrap();
    assert!(db
        .load_snapshot()
        .unwrap()
        .registry
        .find_task("TASK-001")
        .unwrap()
        .is_merged());
}

#[test]
fn dual_write_sync_preserves_operator_and_worker_state_across_restarts() {
    use macc_core::coordinator::engine::sync_storage_with_startup_reconcile;
    use macc_core::coordinator::model::TaskWorktree;
    use macc_core::coordinator_storage::CoordinatorStorageMode;
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let storage = CoordinatorStoragePaths::from_project_paths(&paths);
    fs::create_dir(root.join(".macc")).unwrap();
    fs::write(&paths.config_path, "tools:\n  enabled: []\nautomation:\n  coordinator:\n    storage_mode: dual-write\n    reference_branch: main\n    prd_files: [prd.json]\n").unwrap();
    fs::write(
        root.join("prd.json"),
        r#"{"tasks":[
        {"id":"A","title":"Blocked","priority":"1"},
        {"id":"B","title":"Assigned","priority":"1","exclusive_resources":["build"]}
    ]}"#,
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "prd.json"]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );

    let coordinator = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_macc"))
            .current_dir(root)
            .arg("coordinator")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    coordinator(&["sync"]);
    let db = SqliteStorage::new(storage.clone());
    let mut snapshot = db.load_snapshot().unwrap();
    let stale = serde_json::to_vec(&snapshot.registry).unwrap();
    let b = snapshot.registry.find_task_mut("B").unwrap();
    b.state = "in_progress".into();
    b.assignee = Some("worker-02".into());
    b.worktree = Some(TaskWorktree {
        worktree_path: Some("worker-02".into()),
        branch: Some("task/b".into()),
        ..Default::default()
    });
    b.task_runtime.claim_id = Some("claim-B".into());
    b.task_runtime.attempt = Some(3);
    b.task_runtime.retries = Some(2);
    b.task_runtime.status = Some("running".into());
    b.task_runtime.pid = Some(std::process::id().into());
    snapshot
        .registry
        .recompute_resource_locks("2026-01-01T00:00:00Z");
    db.save_snapshot(&snapshot).unwrap();
    coordinator(&[
        "block-task",
        "--task",
        "A",
        "--reason",
        "pending approval",
        "--clears-when",
        "approved",
    ]);
    let baseline = db.load_registry().unwrap();
    assert_eq!(baseline.find_task("A").unwrap().state, "blocked");
    assert_eq!(baseline.resource_locks["build"].claim_id, "claim-B");
    assert!(!storage.registry_json_path.exists());

    // Each sync runs in a new process. Restore a stale mirror before the
    // second process, then exercise the coordinator's own startup path.
    for restart in [false, true] {
        if restart {
            fs::create_dir_all(storage.registry_json_path.parent().unwrap()).unwrap();
            fs::write(&storage.registry_json_path, &stale).unwrap();
        }
        coordinator(&["sync"]);
        sync_storage_with_startup_reconcile(&paths, CoordinatorStorageMode::DualWrite, false, None)
            .unwrap();
        let live = SqliteStorage::read_only(storage.clone())
            .load_registry()
            .unwrap();
        for id in ["A", "B"] {
            assert_eq!(live.find_task(id), baseline.find_task(id));
        }
        assert_eq!(live.resource_locks, baseline.resource_locks);
    }
}
