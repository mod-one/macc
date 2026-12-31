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

#[test]
fn sync_status_selection_and_resume_share_the_authoritative_registry() {
    use macc_core::coordinator::types::CoordinatorEnvConfig;
    use macc_core::coordinator_storage::CoordinatorReader;
    use macc_core::prd_queue;
    use std::fs;

    for (saved, override_mode) in [
        ("json", None),
        ("sqlite", None),
        ("dual-write", None),
        ("sqlite", Some("json")),
        ("json", Some("dual-write")),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let paths = ProjectPaths::from_root(root);
        let mode = override_mode.unwrap_or(saved);
        fs::create_dir(root.join(".macc")).unwrap();
        let custom = if override_mode.is_some() {
            "    task_registry_file: .macc/custom.json\n"
        } else {
            ""
        };
        // No provider or session services are needed for a queue on hold.
        fs::write(
            &paths.config_path,
            format!(
                "tools: {{enabled: []}}
memory: {{enabled: false}}
context_engine: {{enabled: false}}
code_intelligence: {{enabled: false}}
automation:
  coordinator:
    storage_mode: {saved}
{custom}    reference_branch: main
    prd_files: [prd.json]
"
            ),
        )
        .unwrap();
        fs::write(root.join(".gitignore"), ".macc/\n").unwrap();
        fs::write(
            root.join("prd.json"),
            r#"{"tasks":[
            {"id":"FIX-001","title":"First","priority":"1"},
            {"id":"FIX-002","title":"Second","priority":"2"}
        ]}"#,
        )
        .unwrap();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["add", "prd.json", ".gitignore"]);
        git(root, &["commit", "-qm", "base"]);
        let invoke = |args: &[&str]| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_macc"));
            cmd.current_dir(root).arg("coordinator");
            if let Some(value) = override_mode {
                cmd.args(["--storage-mode", value]);
            }
            cmd.args(args).output().unwrap()
        };
        let coordinator = |args: &[&str]| {
            let out = invoke(args);
            assert!(
                out.status.success(),
                "{saved}/{mode} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let select = || {
            coordinator(&[
                "select-ready-task",
                "--default-tool",
                "test-tool",
                "--enabled-tools-json",
                r#"["test-tool"]"#,
                "--max-parallel",
                "2",
                "--default-base-branch",
                "main",
            ])
        };
        let block = |id| {
            coordinator(&[
                "block-task",
                "--task",
                id,
                "--reason",
                "operator hold",
                "--clears-when",
                "approved",
            ])
        };

        coordinator(&["sync"]);
        let data = CoordinatorStoragePaths::from_project_paths(&paths);
        let expected = match mode {
            "json" if override_mode.is_some() => root.join(".macc/custom.json"),
            "json" => data.registry_json_path.clone(),
            _ => data.sqlite_path.clone(),
        };
        let status = coordinator(&["status"]);
        assert!(
            status.contains(&format!("Registry: {}", expected.display())),
            "{status}"
        );
        assert!(status.contains("Tasks: 2\n  todo: 2"), "{status}");
        assert!(select().starts_with("FIX-001\t"));
        block("FIX-001");
        assert!(select().starts_with("FIX-002\t"));
        coordinator(&["state-increment-retries", "--task-id", "FIX-002"]);
        block("FIX-002");
        coordinator(&["sync"]);

        let sweep = coordinator(&["recover", "--dry-run"]);
        for id in ["FIX-001", "FIX-002"] {
            assert!(
                sweep
                    .lines()
                    .any(|line| line.starts_with(id) && line.contains("blocked_preserved")),
                "{saved}/{mode}: {sweep}"
            );
        }

        // Persist a stopped queue. Both operator holds must reach the resumed
        // child without dispatching a performer or switching storage.
        prd_queue::save(
            root,
            &prd_queue::Progress {
                entries: prd_queue::validate(root, &["prd.json".into()]).unwrap(),
                status: "blocked".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let resumed = invoke(&["resume"]);
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&resumed.stdout),
            String::from_utf8_lossy(&resumed.stderr)
        );
        let archive = root.join(".macc/state/prd-queue-registry-0.json");
        let retained: macc_core::coordinator::model::TaskRegistry = serde_json::from_slice(
            &fs::read(&archive).unwrap_or_else(|e| panic!("{saved}/{mode}: {e}: {report}")),
        )
        .unwrap();
        assert_eq!(retained.tasks.len(), 2, "{saved}/{mode}: {report}");
        for id in ["FIX-001", "FIX-002"] {
            assert_eq!(retained.find_task(id).unwrap().state, "blocked", "{report}");
        }
        let status = coordinator(&["status"]);
        assert!(
            status.contains("Tasks: 2") && status.contains("blocked: 2"),
            "{status}"
        );
        let env = CoordinatorEnvConfig {
            storage_mode: override_mode.map(str::to_owned),
            ..Default::default()
        };
        let registry = CoordinatorReader::configured(&paths, None, &env)
            .unwrap()
            .registry()
            .unwrap();
        assert_eq!(
            registry.find_task("FIX-002").unwrap().task_runtime.retries,
            Some(1)
        );
        if mode == "json" && data.sqlite_path.is_file() {
            assert!(SqliteStorage::read_only(data)
                .load_registry()
                .unwrap()
                .tasks
                .is_empty());
        } else if mode != "json" {
            assert!(!data.registry_json_path.exists());
            assert!(!root.join(".macc/custom.json").exists());
        }
    }
}

fn repo_with_shadowing_tag() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    std::fs::create_dir(root.join(".macc")).unwrap();
    std::fs::write(root.join(".gitignore"), ".macc/\n").unwrap();
    std::fs::write(&paths.config_path, "tools:\n  enabled: []\nautomation:\n  coordinator:\n    reference_branch: main\n    sync_unmerged_branches: false\n    prd_files: [prd.json]\n").unwrap();
    let prd = root.join("prd.json");
    std::fs::write(
        &prd,
        r#"{"tasks":[
        {"id":"FIX-001","title":"Only tagged","priority":"1"},
        {"id":"FIX-002","title":"Delivered","priority":"1"}
    ]}"#,
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    git(root, &["switch", "-qc", "other"]);
    let deliver = |file: &str, id: &str| {
        std::fs::write(root.join(file), "work").unwrap();
        git(root, &["add", file]);
        git(
            root,
            &[
                "commit",
                "-qm",
                &format!("feat: {id} - delivery\n\n[macc:task {id}]"),
            ],
        );
    };
    deliver("absent", "FIX-001");
    git(root, &["tag", "main"]);
    git(root, &["switch", "-q", "main"]);
    git(root, &["branch", "-D", "other"]);
    deliver("present", "FIX-002");

    temp
}

#[test]
fn sync_and_dispatch_require_the_local_branch_even_when_a_tag_has_its_name() {
    use macc_core::coordinator::{
        commit_reconciler, delivery_evidence, types::CoordinatorEnvConfig,
    };

    let temp = repo_with_shadowing_tag();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let prd = root.join("prd.json");
    let sync = |command: &str| {
        Command::new(env!("CARGO_BIN_EXE_macc"))
            .current_dir(root)
            .args(["coordinator", command])
            .env("MACC_INTERNAL_INVOCATION", "1")
            .output()
            .unwrap()
    };
    let config = macc_core::load_canonical_config(&paths.config_path).unwrap();
    let startup = || {
        delivery_evidence::reconcile_before_dispatch(
            root,
            &prd,
            config.automation.coordinator.as_ref(),
            &CoordinatorEnvConfig::default(),
            None,
        )
    };
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let check = || {
        let registry = db.load_snapshot().unwrap().registry;
        assert_eq!(registry.find_task("FIX-001").unwrap().state, "todo");
        assert!(registry.find_task("FIX-002").unwrap().is_merged());
        assert!(!root.join("absent").exists());
    };
    let output = sync("sync");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    check();
    startup().unwrap();
    check();
    let ids = commit_reconciler::discover_committed_task_ids(root, "main").unwrap();
    assert!(ids.contains("FIX-002"));
    assert!(!ids.contains("FIX-001"));
    assert_eq!(
        macc_core::git::latest_commit_with_task_trailer(root, "main", "FIX-001").unwrap(),
        None
    );

    git(root, &["branch", "-m", "trunk"]);
    for cmd in ["sync", "sync-prd"] {
        let output = sync(cmd);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains("refs/heads/main"),
            "{cmd}: {error}"
        );
    }
    assert!(startup()
        .unwrap_err()
        .to_string()
        .contains("refs/heads/main"));
    assert!(commit_reconciler::discover_committed_task_ids(root, "main").is_err());
    check();
}

#[test]
fn moving_the_local_branch_after_discovery_invalidates_the_pending_write() {
    use macc_core::coordinator::types::CoordinatorEnvConfig;
    struct AdvanceBranch<'a>(&'a std::path::Path);
    impl macc_core::coordinator::control_plane::CoordinatorLog for AdvanceBranch<'_> {
        fn note(&self, line: String) -> macc_core::Result<()> {
            if line.contains("matched commit") {
                git(
                    self.0,
                    &["commit", "--allow-empty", "-qm", "concurrent commit"],
                );
            }
            Ok(())
        }
    }
    let temp = repo_with_shadowing_tag();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let config = macc_core::load_canonical_config(&paths.config_path).unwrap();
    // Import both tasks, then advance main after the match but before persistence.
    macc_core::coordinator::control_plane::sync_registry_from_prd_native(
        root,
        &root.join("prd.json"),
        None,
    )
    .unwrap();
    let err = macc_core::service::coordinator_workflow::coordinator_sync_prd(
        &paths,
        config.automation.coordinator.as_ref(),
        &CoordinatorEnvConfig::default(),
        Some(&AdvanceBranch(root)),
    )
    .unwrap_err();
    assert!(err.to_string().contains("moved"), "{err}");
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let registry = db.load_snapshot().unwrap().registry;
    assert_eq!(registry.tasks.len(), 2);
    assert!(registry.tasks.iter().all(|task| task.state == "todo"));
}

#[test]
fn sync_withdraws_and_restores_cross_prd_evidence_across_restarts() {
    // FIX-002 was delivered on main in an earlier PRD. FIX-001 depends on it.
    let temp = repo_with_shadowing_tag();
    let root = temp.path();
    std::fs::write(
        root.join("prd.json"),
        r#"{"tasks":[
        {"id":"FIX-001","title":"Dependent","priority":"1","dependencies":["FIX-002"]}
    ]}"#,
    )
    .unwrap();
    let command = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_macc"))
            .current_dir(root)
            .arg("coordinator")
            .args(args)
            .env("MACC_INTERNAL_INVOCATION", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let ready = || {
        command(&[
            "select-ready-task",
            "--default-tool",
            "test-tool",
            "--enabled-tools-json",
            r#"["test-tool"]"#,
            "--default-base-branch",
            "main",
            "--max-parallel",
            "2",
        ])
        .contains("FIX-001")
    };
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let recorded = || {
        db.load_snapshot()
            .unwrap()
            .registry
            .external_merged_task_ids
            .contains("FIX-002")
    };

    git(root, &["revert", "--no-edit", "HEAD"]);
    command(&["sync"]);
    assert!(!recorded());
    assert!(!ready());
    git(root, &["revert", "--no-edit", "HEAD"]);
    command(&["sync"]);
    assert!(recorded());
    assert!(ready());
    git(root, &["revert", "--no-edit", "HEAD"]);
    assert!(!ready(), "a stale external ID cannot authorize dispatch");
    command(&["sync"]);
    assert!(!recorded());
    assert!(!ready());
}

#[test]
fn sync_reports_conflicts_partial_publication_and_skips_to_automation() {
    for case in ["conflict", "partial", "skipped", "success"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join(".macc")).unwrap();
        std::fs::write(root.join(".gitignore"), ".macc/\n").unwrap();
        std::fs::write(root.join(".macc/macc.yaml"), "tools:\n  enabled: []\nautomation:\n  coordinator:\n    reference_branch: main\n    prd_files: [prd.json]\n").unwrap();
        std::fs::write(
            root.join("prd.json"),
            r#"{"tasks":[
            {"id":"FIX-001","title":"First","priority":"1"},
            {"id":"FIX-002","title":"Second","priority":"1"}
        ]}"#,
        )
        .unwrap();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "Initialize repository"]);
        let file = "review  final.txt";
        let commit = |path: &str, text: &str, subject: &str| {
            std::fs::write(root.join(path), text).unwrap();
            git(root, &["add", path]);
            git(root, &["commit", "-qm", subject]);
        };
        if case == "partial" {
            git(root, &["switch", "-qc", "a"]);
            commit("independent", "a", "feat: FIX-001 - ready");
            git(root, &["switch", "-q", "main"]);
        }
        git(root, &["switch", "-qc", "b"]);
        let id = if case == "skipped" {
            "UNKNOWN-012"
        } else {
            "FIX-002"
        };
        commit(file, "worker", &format!("feat: {id} - ready"));
        git(root, &["switch", "-q", "main"]);
        let failed = matches!(case, "partial" | "conflict");
        if failed {
            commit(file, "local", "Local change");
        }
        let sync = |json: bool| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_macc"));
            cmd.current_dir(root)
                .env("MACC_INTERNAL_INVOCATION", "1")
                .args(["coordinator", "sync"]);
            if json {
                cmd.arg("--json");
            }
            let out = cmd.output().unwrap();
            assert_eq!(
                out.status.code(),
                Some(if failed { 9 } else { 0 }),
                "{case}: {out:?}"
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let output = sync(true);
        let report: serde_json::Value =
            serde_json::from_str(&output).unwrap_or_else(|_| panic!("{output}"));
        let branches = report["branches"].as_array().unwrap();
        assert_eq!(
            report["outcome"],
            match case {
                "partial" => "partial",
                "conflict" => "failed",
                _ => "success",
            }
        );
        if case == "partial" {
            assert_eq!(branches[0]["status"], "merged");
            assert!(root.join("independent").is_file());
        }
        let branch = branches.last().unwrap();
        assert_eq!(branch["branch"], "b");
        assert_eq!(
            branch["status"],
            match case {
                "skipped" => "skipped_task_state",
                "success" => "merged",
                _ => "conflict",
            }
        );
        assert_eq!(branch["paths"], serde_json::json!([file]));
        if failed {
            assert_eq!(std::fs::read_to_string(root.join(file)).unwrap(), "local");
            let message = sync(false);
            assert!(
                message.contains("conflict  b") && message.contains(file),
                "{message}"
            );
        }
    }
}
