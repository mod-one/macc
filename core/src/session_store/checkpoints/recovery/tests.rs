use super::*;
use crate::coordinator_storage::{
    CoordinatorSnapshot, CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage,
};

fn git(root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

pub(crate) fn setup() -> (tempfile::TempDir, String, ContextRequest) {
    setup_with_prd(|_| {})
}

pub(super) fn setup_with_prd(
    edit: impl FnOnce(&mut Value),
) -> (tempfile::TempDir, String, ContextRequest) {
    let tmp = super::super::tests::fixture();
    let root = tmp.path();
    let prd = root.join("prd.json");
    let mut graph: Value =
        serde_json::from_slice(&std::fs::read(root.join("worktree.prd.json")).unwrap()).unwrap();
    edit(&mut graph);
    std::fs::write(&prd, graph.to_string()).unwrap();
    git(root, &["add", "prd.json"]);
    git(root, &["commit", "-qm", "Initial PRD"]);
    crate::save_canonical_config(
        &crate::ProjectPaths::from_root(root),
        &crate::config::CanonicalConfig::default(),
    )
    .unwrap();
    for n in ["worker-01", "worker-02"] {
        let wt = root.join(".macc/worktree").join(n);
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            root,
            &["worktree", "add", "-b", n, wt.to_str().unwrap(), "main"],
        );
        crate::coordinator::helpers::write_worktree_prd_for_task(&prd, "A", &wt).unwrap();
    }
    let old = root.join(".macc/worktree/worker-02");
    let current = root.join(".macc/worktree/worker-01");
    let request = request_for(root, &old);
    let prepared = prepare(root, &request).unwrap();
    let mut task = crate::coordinator::model::Task {
        id: "A".into(),
        state: "blocked".into(),
        ..Default::default()
    };
    task.ensure_worktree().worktree_path = Some(current.display().to_string());
    task.ensure_worktree().branch = Some("worker-01".into());
    task.task_runtime
        .set_last_error_details("E903", "checkpoint", CODE);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    ));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks.push(task);
    storage.save_snapshot(&snapshot).unwrap();
    (tmp, prepared.checkpoint_id.unwrap(), request)
}

pub(super) fn request_for(root: &Path, worker: &Path) -> ContextRequest {
    phase_request(root, worker, "dev")
}
fn phase_request(root: &Path, worker: &Path, phase: &str) -> ContextRequest {
    let spec = json!({"id":"future-tool","performer":{"command":"fake","session":{"enabled":true,"scope":"task_role_tool","create":{"command":"fake","args":["new","{session_id}"]}}}});
    ContextRequest {
        identity: crate::coordinator::session_identity::identity(
            root,
            worker,
            "A",
            crate::coordinator::session_identity::role_for_phase(phase),
            "future-tool",
            &spec,
            &crate::coordinator::session_identity::SessionRouting {
                tier: "".into(),
                mode: "auto".into(),
            },
        )
        .unwrap(),
        phase: phase.into(),
    }
}

#[test]
fn every_phase_checks_final_sources_without_spending_an_invocation() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-02");
    let file = worker.join("worktree.prd.json");
    let original = std::fs::read_to_string(&file).unwrap();
    for phase in ["dev", "fix", "review", "test"] {
        let request = phase_request(root, &worker, phase);
        prepare(root, &request).unwrap();
        super::super::verify_launch(root, "A", phase, &worker).unwrap();
        let before = revision(root, &["A".into()]).unwrap();
        std::fs::write(&file, original.replace("Validate", "Different requirement")).unwrap();
        let err = super::super::verify_launch(root, "A", phase, &worker)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(CODE) && err.contains("source_hashes."),
            "{err}"
        );
        assert_eq!(revision(root, &["A".into()]).unwrap(), before);
        std::fs::write(&file, &original).unwrap();
    }
}

#[test]
fn decision_refresh_recovers_dirty_fix_without_rebinding_historical_review() {
    assert_dirty_fix_recovers(false);
}

#[test]
fn published_worker_decision_resumes_retained_fix_in_coordinator_sync() {
    assert_dirty_fix_recovers(true);
}

fn assert_dirty_fix_recovers(revise_contract: bool) {
    use crate::coordinator::{decisions as dm, engine};
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let worker = root.join(".macc/worktree/worker-01");
    if revise_contract {
        std::fs::write(worker.join("implementation.txt"), "retained implementation").unwrap();
        git(&worker, &["add", "implementation.txt"]);
        git(
            &worker,
            &["commit", "-qm", "Retained unmerged implementation"],
        );
    }
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    let p = dm::Policy {
        enabled: true,
        human_question_min_risk: dm::Consultation::NeverAsk,
        ..Default::default()
    };
    let cfg = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    cfg.decisions = Some(p.clone());
    cfg.reference_branch = Some("main".into());
    cfg.prd_file = Some("prd.json".into());
    crate::save_canonical_config(&paths, &config).unwrap();
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    let mut store = dm::Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("prd.json"), "main", &snapshot.registry)
        .unwrap();
    let preview = reconcile(root, &id, None).unwrap();
    reconcile(root, &id, preview["current_sha256"].as_str()).unwrap();
    let review = phase_request(root, &worker, "review");
    let prepared = prepare(root, &review).unwrap();
    let old_review = super::super::tests::claim(root, &review, &prepared);
    let review_context = store
        .issue(&plan, "A", "historical-review", "review", &worker, &p)
        .unwrap()
        .0;
    store
        .issued(
            &plan.id,
            "historical-review",
            "review",
            &review_context.render(),
            &p,
        )
        .unwrap();
    let historical = finish(
        root,
        &FinishRequest {
            key: old_review.key.clone(),
            phase: "review".into(),
            result: "changes_requested".into(),
            acknowledged: true,
        },
    )
    .unwrap();
    release(root, &old_review.key, true).unwrap();
    let (db, _) = db::active(root).unwrap();
    let before: (String, String) = db
        .query_row(
            "SELECT content_json,content_sha256 FROM task_checkpoints WHERE id=?1",
            [&historical.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let fix = phase_request(root, &worker, "fix");
    let prepared = prepare(root, &fix).unwrap();
    let lease = super::super::tests::claim(root, &fix, &prepared);
    std::fs::write(worker.join("code.txt"), "staged correction").unwrap();
    git(&worker, &["add", "code.txt"]);
    std::fs::write(
        worker.join("code.txt"),
        "unfinished correction after staged version",
    )
    .unwrap();
    std::fs::write(worker.join("proof.txt"), "untracked validation evidence").unwrap();
    let mut question = json!({"idempotency_key":"fix-clarification","task_id":"A","kind":"clarification","question":"Which equivalent internal label?","context":"Read existing conventions","investigated":["Checked existing code"],"recommendation":"Keep the existing label","risk":"low","impact":{"evidence":["Existing convention"]}});
    if revise_contract {
        question["kind"] = json!("decision");
        question["options"] = json!([{"id":"align","label":"Align revision","consequences":["Retain the verification obligation"]}]);
        question["recommended_option_id"] = json!("align");
        question["proposed_patch"] = json!({
            "plan_id":plan.id,"base_graph_version":plan.graph_version,"idempotency_key":"aligned-revision",
            "reason":"Use the published revision, without accepting it as verified",
            "operations":(["A","B"].map(|id| json!({"op":"update_task","task_id":id,
                "changes":{"acceptance_criteria":[{"id":"AC1","text":"Validate the published revision"}]}})))
        });
    }
    let d = store
        .submit(
            &plan,
            serde_json::from_value(question).unwrap(),
            "agent:A:fix",
            "agent",
            &p,
        )
        .unwrap();
    assert_eq!(d.status, "resolved");
    if revise_contract {
        assert!(d.resolution.as_ref().unwrap().patch_applied);
        assert!(store.supervisor_responses().unwrap().is_empty());
        store.project(root).unwrap();
    }
    assert_eq!(
        crate::session_store::decision_wait::heartbeat_state(root, &lease.key, "fix-source")
            .unwrap()["status"],
        "waiting_decision"
    );
    let captured = finish(
        root,
        &FinishRequest {
            key: lease.key.clone(),
            phase: "fix".into(),
            result: "interrupted".into(),
            acknowledged: false,
        },
    )
    .unwrap();
    assert_eq!(captured.validation["capture"]["resume_required"], true);
    assert!(captured.validation["capture"]["resume_reason"]
        .as_str()
        .unwrap()
        .contains("native decision binding changed"));
    let finished = latest(
        &db,
        &db::active(root).unwrap().1.project_id,
        "A",
        "performer",
    )
    .unwrap()
    .unwrap();
    release(root, &lease.key, false).unwrap();
    let task = &mut snapshot.registry.tasks[0];
    task.tool = Some("future-tool".into());
    task.task_runtime.current_phase = Some("fix".into());
    task.task_runtime.set_last_error_details(
        "E903",
        "decisions",
        "DM_STALE: native binding changed",
    );
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("context_refresh"));
    storage.save_snapshot(&snapshot).unwrap();
    if revise_contract {
        let scoped = worker.join("worktree.prd.json");
        let old = std::fs::read(&scoped).unwrap();
        let mut external: Value = serde_json::from_slice(&old).unwrap();
        external["tasks"][0]["notes"] = json!("Independent local edit");
        std::fs::write(&scoped, external.to_string()).unwrap();
        assert!(ensure_decision_context_ready(root, "A")
            .unwrap_err()
            .to_string()
            .contains("matches neither published contract"));
        assert_eq!(
            std::fs::read_to_string(&scoped).unwrap(),
            external.to_string()
        );
        std::fs::write(&scoped, old).unwrap();

        std::fs::write(
            worker.join("proof.txt"),
            "external edit with a published patch",
        )
        .unwrap();
        assert!(matches!(
            ensure_decision_context_ready(root, "A"),
            Err(crate::MaccError::CheckpointWorktreeReview { .. })
        ));
        std::fs::write(worker.join("proof.txt"), "untracked validation evidence").unwrap();
        preview_decision_context(root, "A").unwrap();
        // Dispatch may already have materialized the new PRD before the stopped fix is recovered.
        crate::coordinator::helpers::write_worktree_prd_for_task(
            &root.join("prd.json"),
            "A",
            &worker,
        )
        .unwrap();
        dm::sync(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
        assert_eq!(
            snapshot.registry.tasks[0].state, "changes_requested",
            "{:?}",
            snapshot.registry.tasks[0].task_runtime
        );
        assert!(snapshot.registry.tasks[0]
            .task_runtime
            .last_error_code
            .is_none());
        storage.save_snapshot(&snapshot).unwrap();
        let receipt: String = db.query_row("SELECT payload_json FROM session_events WHERE event_type='checkpoint_reconciled' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        let receipt: Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["contract_transition"]["decision_id"], d.id);
        assert_eq!(
            receipt["contract_transition"]["graph_version"],
            plan.graph_version + 1
        );
        assert_eq!(
            receipt["contract_transition"]["authority"],
            "native_decision"
        );
        assert!(std::fs::read_to_string(scoped)
            .unwrap()
            .contains("Validate the published revision"));
    } else {
        ensure_decision_context_ready(root, "A").unwrap();
    }
    ensure_task_ready(root, "A").unwrap();
    std::fs::write(
        worker.join("proof.txt"),
        "concurrent external edit before requeue",
    )
    .unwrap();
    let error = ensure_task_ready(root, "A").unwrap_err();
    let drift = error.to_string();
    let crate::MaccError::CheckpointWorktreeReview { id, sha, .. } = error else {
        panic!("{drift}")
    };
    std::fs::write(worker.join("proof.txt"), "edited again after preview").unwrap();
    assert!(reconcile(root, &id, Some(&sha))
        .unwrap_err()
        .to_string()
        .contains("preview again"));
    assert!(drift.contains("worktree_dirty_digest"));
    assert!(drift.contains(WORKTREE_DRIFT));
    assert!(drift.contains("inspect retained or external writes"));
    std::fs::write(worker.join("proof.txt"), "untracked validation evidence").unwrap();
    let after: (String, String, String) = db
        .query_row(
            "SELECT content_json,content_sha256,validation_state FROM task_checkpoints WHERE id=?1",
            [&historical.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((after.0, after.1), before);
    assert_eq!(after.2, "fresh_review_required");
    assert_eq!(
        git_state::text(&worker, &["show", ":code.txt"]).unwrap(),
        "staged correction"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("proof.txt")).unwrap(),
        "untracked validation evidence"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("code.txt")).unwrap(),
        "unfinished correction after staged version"
    );
    let active = latest(
        &db,
        &db::active(root).unwrap().1.project_id,
        "A",
        "performer",
    )
    .unwrap()
    .unwrap();
    assert_eq!(active.worktree_dirty_digest, finished.worktree_dirty_digest);
    if !revise_contract {
        crate::service::coordinator_workflow::coordinator_unblock_task(
            &paths,
            config.automation.coordinator.as_ref(),
            &Default::default(),
            "A",
            "Native context refreshed; retain fix",
        )
        .unwrap();
    }
    super::super::verify_launch(root, "A", "fix", &worker).unwrap();
    let registry = storage.load_registry().unwrap();
    assert_eq!(registry.tasks[0].state, "changes_requested");
    let mut value = registry.to_value().unwrap();
    let mut phases = crate::config::PhasesConfig::default();
    phases.testing.enabled = false;
    phases.review.enabled = false;
    for mode in ["fix", "review"] {
        let actions = engine::build_advance_actions(
            &value,
            &Default::default(),
            "2026-11-15T01:48:00Z",
            Some(1),
            &phases,
            false,
        )
        .unwrap();
        let [engine::AdvanceTaskAction::RunPhase {
            transition,
            mode: actual,
            ..
        }] = actions.as_slice()
        else {
            panic!("{actions:?}")
        };
        assert_eq!(*actual, mode);
        if mode == "fix" {
            engine::apply_phase_outcome_in_registry(
                &mut value,
                "A",
                mode,
                *transition,
                None,
                None,
                "2026-11-15T01:48:00Z",
            )
            .unwrap();
        }
    }
    assert!(store
        .complete(
            &plan.id,
            "historical-review",
            "review",
            &format!("MACC_DECISION_ACK: {}", review_context.context_digest),
            &p
        )
        .unwrap_err()
        .to_string()
        .contains("DM_STALE"));
    if revise_contract {
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0].task_runtime.current_phase = Some("review".into());
        storage.save_snapshot(&snapshot).unwrap();
        let scoped = worker.join("worktree.prd.json");
        let published = std::fs::read(&scoped).unwrap();
        let mut external: Value = serde_json::from_slice(&published).unwrap();
        external["tasks"][0]["acceptance_criteria"] = json!(["Unpublished reviewer criteria"]);
        std::fs::write(&scoped, external.to_string()).unwrap();
        assert!(ensure_task_ready(root, "A").is_err());
        assert!(prepare(root, &review).is_err());
        std::fs::write(scoped, published).unwrap();
        ensure_task_ready(root, "A").unwrap();
    }
    super::super::verify_launch(root, "A", "review", &worker).unwrap();
    let fresh = prepare(root, &review).unwrap();
    let fresh_review = super::super::tests::claim(root, &review, &fresh);
    assert_ne!(
        fresh_review.provider_session_id,
        old_review.provider_session_id
    );
    assert!(fresh.prompt.contains("Fresh independent review"));
    release(root, &fresh_review.key, false).unwrap();
    // Later edits cannot be laundered through another context refresh.
    std::fs::write(worker.join("proof.txt"), "external edit after checkpoint").unwrap();
    let err = ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("worktree_dirty_digest")
            && err.contains("phase=")
            && err.contains("role=")
            && err.contains("checkpoint")
    );
}

#[test]
fn decision_refresh_refuses_ambiguous_or_conflicting_phase_metadata() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    snapshot.registry.tasks[0].task_runtime.current_phase = Some("fix".into());
    snapshot.registry.tasks[0]
        .task_runtime
        .extra
        .insert("decision_context".into(), json!({"phase":"review"}));
    storage.save_snapshot(&snapshot).unwrap();
    assert!(ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains("disagrees"));
    snapshot.registry.tasks[0].task_runtime.current_phase = None;
    snapshot.registry.tasks[0]
        .task_runtime
        .extra
        .remove("decision_context");
    storage.save_snapshot(&snapshot).unwrap();
    prepare(
        root,
        &phase_request(root, &root.join(".macc/worktree/worker-02"), "review"),
    )
    .unwrap();
    assert!(ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains("ambiguous"));
}

#[test]
fn checkpoint_recovery_preserves_live_and_unexpired_leases_and_reaps_only_dead_expired_owners() {
    let (tmp, _, request) = setup();
    let root = tmp.path();
    let prepared = prepare(root, &request).unwrap();
    let id = prepared.checkpoint_id.as_ref().unwrap();
    let grant = super::super::tests::claim(root, &request, &prepared);
    let (db, _) = db::active(root).unwrap();
    assert!(reconcile(root, id, None)
        .unwrap_err()
        .to_string()
        .contains("active lease"));
    db.execute("UPDATE session_leases SET expires_at=0", [])
        .unwrap();
    assert_eq!(maintain(root).unwrap(), 0);
    assert!(reconcile(root, id, None)
        .unwrap_err()
        .to_string()
        .contains("active lease"));
    db.execute(
        "UPDATE session_leases SET owner_process_id=99999999,expires_at=?1",
        [now() + 3600],
    )
    .unwrap();
    assert_eq!(maintain(root).unwrap(), 0);
    assert!(reconcile(root, id, None)
        .unwrap_err()
        .to_string()
        .contains("active lease"));
    let revision_before = revision(root, &["A".into()]).unwrap();
    db.execute("UPDATE session_leases SET expires_at=0", [])
        .unwrap();
    assert_ne!(revision(root, &["A".into()]).unwrap(), revision_before);
    assert_eq!(maintain(root).unwrap(), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM session_leases", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT status FROM logical_sessions WHERE id=?1",
            [&grant.key.session_id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "abandoned"
    );
    assert!(!db
        .query_row(
            "SELECT exists(SELECT 1 FROM session_events WHERE event_type='checkpoint_completed')",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
}

#[test]
fn delivered_checkpoints_are_retired_without_deleting_evidence_or_reopening_tasks() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    snapshot.registry.tasks[0].state = "merged".into();
    storage.save_snapshot(&snapshot).unwrap();
    let (db, _) = db::active(root).unwrap();
    let before: (String, String) = db
        .query_row(
            "SELECT content_json,content_sha256 FROM task_checkpoints WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(diagnostics(root)
        .unwrap()
        .iter()
        .all(|d| d["task_id"] != "A"));
    assert!(maintain(root).unwrap() > 0);
    assert_eq!(maintain(root).unwrap(), 0);
    let after: (String, String, String) = db
        .query_row(
            "SELECT content_json,content_sha256,validation_state FROM task_checkpoints WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((after.0, after.1), before);
    assert_eq!(after.2, "retired");
    assert_eq!(
        storage.load_snapshot().unwrap().registry.tasks[0].state,
        "merged"
    );
    assert!(reconcile(root, &id, None)
        .unwrap_err()
        .to_string()
        .contains("delivered"));
    // The configured JSON registry also remains authoritative when an old
    // SQLite coordinator database is still present.
    let mut config = crate::config::CanonicalConfig::default();
    let cfg = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    cfg.storage_mode = Some("json".into());
    cfg.task_registry_file = Some(".macc/custom-registry.json".into());
    crate::save_canonical_config(&paths, &config).unwrap();
    let mut json_paths = CoordinatorStoragePaths::from_project_paths(&paths);
    json_paths.registry_json_path = root.join(".macc/custom-registry.json");
    crate::coordinator_storage::JsonStorage::new(json_paths)
        .save_snapshot(&snapshot)
        .unwrap();
    snapshot.registry.tasks[0].state = "blocked".into();
    storage.save_snapshot(&snapshot).unwrap();
    db.execute(
        "UPDATE task_checkpoints SET validation_state='needs_reconciliation' WHERE id=?1",
        [&id],
    )
    .unwrap();
    assert!(diagnostics(root).unwrap().is_empty());
    assert!(maintain(root).unwrap() > 0);
    assert_eq!(
        storage.load_snapshot().unwrap().registry.tasks[0].state,
        "blocked"
    );
}

#[test]
fn reconciliation_uses_the_actual_worker_and_changed_authoritative_contract() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-01");
    let old = root.join(".macc/worktree/worker-02/worktree.prd.json");
    let retained = std::fs::read(&old).unwrap();
    let prd = root.join("prd.json");
    let text = std::fs::read_to_string(&prd)
        .unwrap()
        .replace("Validate", "New reviewed scope");
    std::fs::write(&prd, text).unwrap();
    let local_before = std::fs::read(worker.join("worktree.prd.json")).unwrap();
    let preview = reconcile(root, &id, None).unwrap();
    assert_eq!(preview["diagnostic"]["execution_worktree"], json!(worker));
    assert_eq!(preview["diagnostic"]["requires_contract_review"], true);
    assert_eq!(
        std::fs::read(worker.join("worktree.prd.json")).unwrap(),
        local_before
    );
    assert!(ensure_task_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains(CODE));
    let applied = reconcile(root, &id, preview["current_sha256"].as_str()).unwrap();
    let resumed = prepare(root, &request_for(root, &worker)).unwrap();
    assert!(resumed.prompt.contains("New reviewed scope"));
    assert_eq!(std::fs::read(old).unwrap(), retained);
    let lease = super::super::tests::claim(root, &request_for(root, &worker), &resumed);
    release(root, &lease.key, true).unwrap();
    assert!(reconcile(root, &id, preview["current_sha256"].as_str()).is_err());
    assert!(applied["checkpoint"].is_string());
    let (db, _) = db::active(root).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM session_events WHERE event_type='checkpoint_reconciled'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(count > 0);
}

#[test]
fn reviewed_plan_is_invalidated_by_prd_worker_assignment_or_file_changes() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let preview = reconcile(root, &id, None).unwrap();
    let worker = root.join(".macc/worktree/worker-01");
    std::fs::write(worker.join("unfinished.txt"), "new work").unwrap();
    assert!(reconcile(root, &id, preview["current_sha256"].as_str()).is_err());
    let preview = reconcile(root, &id, None).unwrap();
    std::fs::write(
        root.join("prd.json"),
        std::fs::read_to_string(root.join("prd.json"))
            .unwrap()
            .replace("Validate", "Changed again"),
    )
    .unwrap();
    assert!(reconcile(root, &id, preview["current_sha256"].as_str()).is_err());
    assert_eq!(
        std::fs::read_to_string(worker.join("unfinished.txt")).unwrap(),
        "new work"
    );
}

#[test]
fn automatic_rebinding_preserves_requirements_but_never_discards_old_work() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    std::fs::write(old.join("unfinished.txt"), "retain me").unwrap();
    assert!(reconcile(root, &id, None)
        .unwrap_err()
        .to_string()
        .contains("not integrated"));
    std::fs::remove_file(old.join("unfinished.txt")).unwrap();
    ensure_task_ready(root, "A").unwrap();
    let worker = root.join(".macc/worktree/worker-01");
    assert!(prepare(root, &request_for(root, &worker)).is_ok());
}

#[test]
fn active_lease_prevents_reconciliation() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-01");
    ensure_task_ready(root, "A").unwrap();
    let req = request_for(root, &worker);
    let p = prepare(root, &req).unwrap();
    let lease = super::super::tests::claim(root, &req, &p);
    assert!(reconcile(root, p.checkpoint_id.as_deref().unwrap(), None).is_err());
    release(root, &lease.key, true).unwrap();
    assert!(reconcile(root, &id, None).is_err());
}

#[test]
fn unblock_rejects_unreviewed_contract_without_clearing_the_task() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let prd = root.join("prd.json");
    std::fs::write(
        &prd,
        std::fs::read_to_string(&prd)
            .unwrap()
            .replace("Validate", "Unreviewed contract"),
    )
    .unwrap();
    let paths = crate::ProjectPaths::from_root(root);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let before = storage.load_registry().unwrap();
    let request =
        crate::coordinator::control::Request::new(&before.tasks[0], "attempted recovery").unwrap();
    let error = crate::service::coordinator_workflow::unblocking::apply(
        &paths,
        None,
        &crate::coordinator::types::CoordinatorEnvConfig::default(),
        &request,
    )
    .unwrap_err();
    assert!(error.to_string().contains(CODE));
    assert_eq!(storage.load_registry().unwrap(), before);
}

#[test]
fn a_preview_is_bound_to_the_registry_assignment() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let plan = reconcile(root, &id, None).unwrap();
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    ));
    let mut snapshot = storage.load_snapshot().unwrap();
    snapshot.registry.tasks[0].ensure_worktree().worktree_path =
        Some(root.join(".macc/worktree/worker-02").display().to_string());
    snapshot.registry.tasks[0].ensure_worktree().branch = Some("worker-02".into());
    storage.save_snapshot(&snapshot).unwrap();
    assert!(reconcile(root, &id, plan["current_sha256"].as_str())
        .unwrap_err()
        .to_string()
        .contains("source changed"));
}

#[test]
fn supervisor_revision_is_stable_and_changes_after_reviewed_reconciliation() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let ids = vec!["A".into()];
    let before = revision(root, &ids).unwrap();
    assert_eq!(before, revision(root, &ids).unwrap());
    let preview = reconcile(root, &id, None).unwrap();
    reconcile(root, &id, preview["current_sha256"].as_str()).unwrap();
    assert_ne!(before, revision(root, &ids).unwrap());
}

#[test]
fn physical_relocation_guard_refuses_a_live_session_on_either_checkout() {
    let (tmp, id, request) = setup();
    let root = tmp.path();
    let old = Path::new(request.identity["execution_root"].as_str().unwrap());
    let current = root.join(".macc/worktree/worker-01");
    let grant = crate::session_store::acquire(
        root,
        &crate::session_store::AcquireRequest {
            identity: request.identity.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: std::process::id() as i64,
            preferred_provider_id: None,
            generate_provider_id: true,
            checkpoint_id: Some(id),
        },
    )
    .unwrap();
    assert!(idle_worktrees(root, &[&current, old]).is_err());
    crate::session_store::release(root, &grant.key, false).unwrap();
    assert!(idle_worktrees(root, &[&current, old]).unwrap().is_some());
}

#[test]
fn public_unblock_relocates_a_reserved_worker_before_checkpoint_branch_validation() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let from = root.join(".macc/worktree/worker-01");
    let reserved = root.join(".macc/worktree/integration");
    let branch = "ai/future-tool/legacy";
    git(&from, &["branch", "-m", branch]);
    git(
        root,
        &[
            "worktree",
            "move",
            from.to_str().unwrap(),
            reserved.to_str().unwrap(),
        ],
    );
    std::fs::create_dir_all(reserved.join(".macc")).unwrap();
    std::fs::write(reserved.join(".macc/worktree.json"), json!({
        "id":"integration","slug":"integration","tool":"future-tool","base":"main","branch":branch
    }).to_string()).unwrap();
    git(&reserved, &["checkout", "--detach"]);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    let task = &mut snapshot.registry.tasks[0];
    task.tool = Some("future-tool".into());
    task.ensure_worktree().worktree_path = Some(reserved.to_string_lossy().into());
    task.ensure_worktree().branch = Some(branch.into());
    task.task_runtime.current_phase = Some("review".into());
    task.task_runtime.set_last_error_details(
        "E901",
        "worktree_ownership",
        "Legacy reserved collision",
    );
    let request = crate::coordinator::control::Request::new(
        task,
        "Restore retained ownership and revalidate",
    )
    .unwrap();
    storage.save_snapshot(&snapshot).unwrap();
    let config = crate::config::CoordinatorConfig {
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    crate::service::coordinator_workflow::unblocking::apply(
        &paths,
        Some(&config),
        &crate::coordinator::types::CoordinatorEnvConfig::default(),
        &request,
    )
    .unwrap();
    let after = storage.load_registry().unwrap();
    let task = &after.tasks[0];
    assert_ne!(task.worktree_path(), Some(reserved.to_str().unwrap()));
    assert_eq!(task.branch(), Some(branch));
    assert_eq!(task.state, "testing");
    assert!(task
        .task_runtime
        .extra
        .contains_key("review_refresh_required"));
    ensure_task_ready(root, "A").unwrap();
}

#[test]
fn supervisor_preserves_missing_evidence_across_a_published_prerequisite_repair() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    // The destination includes the supervisor's source repair, so whole-tree
    // hashes differ even after the retained evidence has been copied correctly.
    std::fs::write(target.join("prerequisite.rs"), "pub fn repaired() {}\n").unwrap();
    git(&target, &["add", "prerequisite.rs"]);
    git(&target, &["commit", "-m", "supervisor prerequisite"]);
    std::fs::create_dir_all(old.join("evidence")).unwrap();
    std::fs::write(old.join("evidence/result.json"), "{\"verified\":false}").unwrap();
    assert!(reconcile(root, &id, None).is_err());
    let diagnostics = diagnostics(root).unwrap();
    assert!(diagnostics
        .iter()
        .any(|d| d["task_id"] == "A" && d["error"].is_string()));
    let receipt = preserve_task_work(root, "A").unwrap();
    assert_eq!(receipt["copied"].as_array().unwrap().len(), 1);
    assert_eq!(
        std::fs::read(old.join("evidence/result.json")).unwrap(),
        std::fs::read(target.join("evidence/result.json")).unwrap()
    );
    assert!(
        git_state::text(&target, &["ls-files", "--", "evidence/result.json"])
            .unwrap()
            .is_empty()
    );
    assert_eq!(preserve_task_work(root, "A").unwrap()["copied"], json!([]));
    ensure_task_ready(root, "A").unwrap();
    assert!(prepare(root, &request_for(root, &target)).is_ok());
    let (db, _) = db::active(root).unwrap();
    let events:i64=db.query_row("SELECT count(*) FROM session_events WHERE event_type='checkpoint_retained_file_copied'",[],|r|r.get(0)).unwrap();
    assert_eq!(events, 1);
}

#[test]
fn retained_transfer_preflights_conflicts_and_never_overwrites_or_copies_partially() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    std::fs::write(old.join("a-missing.txt"), "retain").unwrap();
    std::fs::write(old.join("z-conflict.txt"), "old").unwrap();
    std::fs::write(target.join("z-conflict.txt"), "new").unwrap();
    assert!(preserve_task_work(root, "A")
        .unwrap_err()
        .to_string()
        .contains("conflicts"));
    assert!(!target.join("a-missing.txt").exists());
    assert_eq!(
        std::fs::read_to_string(target.join("z-conflict.txt")).unwrap(),
        "new"
    );
    assert_eq!(
        std::fs::read_to_string(old.join("a-missing.txt")).unwrap(),
        "retain"
    );
}

#[test]
fn retained_transfer_refuses_changed_requirements_and_active_source_leases() {
    let (tmp, id, request) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    let grant = crate::session_store::acquire(
        root,
        &crate::session_store::AcquireRequest {
            identity: request.identity.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: std::process::id() as i64,
            preferred_provider_id: None,
            generate_provider_id: true,
            checkpoint_id: Some(id),
        },
    )
    .unwrap();
    std::fs::write(old.join("retained.txt"), "retain").unwrap();
    assert!(preserve_task_work(root, "A").is_err());
    assert!(!target.join("retained.txt").exists());
    crate::session_store::release(root, &grant.key, false).unwrap();
    let prd = root.join("prd.json");
    let before = std::fs::read_to_string(&prd).unwrap();
    std::fs::write(&prd, before.replace("Validate", "New requirements")).unwrap();
    assert!(preserve_task_work(root, "A")
        .unwrap_err()
        .to_string()
        .contains("changed task requirements"));
    assert!(!target.join("retained.txt").exists());
}

#[test]
fn retained_transfer_preserves_tracked_staged_and_unstaged_versions() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    let name = ".gitignore";
    let original = std::fs::read(old.join(name)).unwrap();
    let staged = [original.as_slice(), b"first-edit\n"].concat();
    std::fs::write(old.join(name), &staged).unwrap();
    git(&old, &["add", "--", name]);
    // The disk now matches HEAD; only the index reveals the retained work.
    std::fs::write(old.join(name), &original).unwrap();
    let receipt = preserve_task_work(root, "A").unwrap();
    assert_eq!(receipt["copied"][0]["staged"], true);
    for tree in [&old, &target] {
        assert_eq!(
            git_state::git(tree, &["show", ":.gitignore"]).unwrap(),
            staged
        );
        assert_eq!(std::fs::read(tree.join(name)).unwrap(), original);
    }
    assert_eq!(preserve_task_work(root, "A").unwrap()["copied"], json!([]));
    std::fs::write(
        old.join(name),
        [staged.as_slice(), b"second-edit\n"].concat(),
    )
    .unwrap();
    preserve_task_work(root, "A").unwrap();
    assert_eq!(
        std::fs::read(old.join(name)).unwrap(),
        std::fs::read(target.join(name)).unwrap()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target.join(name), old.join("linked-file")).unwrap();
        assert!(preserve_task_work(root, "A").is_err());
        assert!(!target.join("linked-file").exists());
    }
}

#[test]
fn retained_transfer_checks_destination_index_before_copying_any_path() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let a = root.join(".macc/worktree/worker-02");
    let b = root.join(".macc/worktree/worker-01");
    let name = "prd.json";
    let orig = std::fs::read(b.join(name)).unwrap();
    std::fs::write(b.join(name), "target staged").unwrap();
    git(&b, &["add", name]);
    std::fs::write(b.join(name), orig).unwrap();
    std::fs::write(a.join(name), "source edit").unwrap();
    std::fs::write(a.join("a-first"), "new file").unwrap();
    let e = preserve_task_work(root, "A").unwrap_err().to_string();
    assert!(
        e.contains("conflicts") && e.contains("target staged"),
        "{e}"
    );
    assert!(!b.join("a-first").exists());
}

#[test]
fn released_attempt_with_remaining_edits_reuses_only_its_idle_worker() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-02");
    let mut registry = maintenance::registry(root).unwrap();
    let task = registry.find_task_mut("A").unwrap();
    task.worktree = None;
    task.task_runtime.last_worktree_path = Some(worker.display().to_string());
    task.task_runtime.last_branch = Some("worker-02".into());
    let task = task.clone();
    assert!(retry_worker(root, &registry, &task, "main")
        .unwrap()
        .is_none());
    std::fs::write(worker.join("archive.rs"), "retained").unwrap();
    let binding = retry_worker(root, &registry, &task, "main")
        .unwrap()
        .unwrap();
    assert_eq!(binding.path, worker.display().to_string());
    // Older retry records can have lost both the current and previous bindings.
    let mut detached = task.clone();
    detached.task_runtime.last_worktree_path = None;
    detached.task_runtime.last_branch = None;
    detached.task_runtime.retries = Some(1);
    assert_eq!(
        retry_worker(root, &registry, &detached, "main")
            .unwrap()
            .unwrap()
            .path,
        binding.path
    );
    let mut other = task.clone();
    other.id = "B".into();
    other.state = "in_progress".into();
    other.ensure_worktree().worktree_path = Some(binding.path);
    registry.tasks.push(other);
    let error = retry_worker(root, &registry, &task, "main").unwrap_err();
    assert!(error.to_string().contains("belongs to task B"));
}

#[test]
fn prelaunch_recovery_uses_the_original_idle_checkout_and_keeps_attempts() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let a = root.join(".macc/worktree/worker-02");
    let b = root.join(".macc/worktree/worker-01");
    std::fs::write(a.join("archive.rs"), "local changes").unwrap();
    let paths = crate::ProjectPaths::from_root(root);
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.task_runtime.current_phase = Some("dev".into());
    task.task_runtime.last_error_origin = Some("checkpoint_preflight".into());
    task.task_runtime.completion_kind = Some("error_with_changes".into());
    task.task_runtime.retries = Some(1);
    task.task_runtime.claim_id = Some("preflight".into());
    task.task_runtime.run_id = Some("queue".into());
    task.task_runtime.coordinator_epoch = Some(1);
    task.task_runtime.started_at = Some("2026-12-06T10:35:46Z".into());
    task.task_runtime.result_explanation = Some(
        "Checkpoint recovery is required before a provider invocation; existing work was preserved"
            .into(),
    );
    let expected = task.clone();
    storage.save_snapshot(&snapshot).unwrap();
    for (run, ts, claim, text) in [
        (
            "queue",
            "2026-12-06T10:35:34Z",
            "old-claim",
            "Verification still open",
        ),
        (
            "other",
            "2026-12-06T10:35:41Z",
            "unrelated",
            "Unrelated result",
        ),
    ] {
        storage.append_event(&json!({"event_id":claim,"run_id":run,"claim_id":claim,"coordinator_epoch":1,
            "seq":1,"ts":ts,"task_id":"A","phase":"dev","type":"phase_result","source":"performer","status":"failed",
            "payload":{"result_kind":"error_with_changes","result_exp":text}})).unwrap();
    }
    let receipt = recover_prelaunch(root, &expected).unwrap();
    assert_eq!(receipt["resumed_worktree"], a.to_str().unwrap());
    let r = storage.load_registry().unwrap();
    let task = r.find_task("A").unwrap();
    assert_eq!(task.worktree_path(), a.to_str());
    assert!(task.is_awaiting_same_worktree_retry());
    assert_eq!(task.task_runtime.retries_count(), 1);
    assert_eq!(
        task.task_runtime.result_explanation.as_deref(),
        Some("Verification still open")
    );
    assert!(recover_prelaunch(root, &expected).is_err());
    assert!(!b.join("archive.rs").exists());
}

#[test]
fn single_prd_resume_reports_performer_and_conflicting_diff_without_restarting() {
    let (tmp, _, _) = setup();
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.task_runtime.current_phase = Some("dev".into());
    task.task_runtime.last_error_origin = Some("checkpoint_preflight".into());
    task.task_runtime.result_explanation = Some("RC-03 verification still open".into());
    storage.save_snapshot(&snapshot).unwrap();
    for (worker, edit) in [
        ("worker-02", "source edit"),
        ("worker-01", "destination edit"),
    ] {
        std::fs::write(
            paths
                .macc_dir
                .join("worktree")
                .join(worker)
                .join("archive.rs"),
            edit,
        )
        .unwrap();
    }

    let message = crate::prd_queue::recovery::stopped(&paths, None)
        .unwrap_err()
        .to_string();
    for expected in [
        "RC-03 verification still open",
        "archive.rs",
        "-destination edit",
        "+source edit",
    ] {
        assert!(message.contains(expected), "{message}");
    }
    assert_eq!(
        storage.load_registry().unwrap().tasks,
        snapshot.registry.tasks
    );
}

#[test]
fn retained_copy_does_not_undo_a_tracked_deletion_in_the_destination() {
    let (tmp, _, _) = setup();
    let root = tmp.path();
    let old = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    std::fs::write(old.join("later.txt"), "retained").unwrap();
    std::fs::write(target.join("later.txt"), "new implementation").unwrap();
    git(&target, &["add", "later.txt"]);
    git(&target, &["commit", "-m", "new prerequisite file"]);
    std::fs::remove_file(target.join("later.txt")).unwrap();
    assert!(preserve_task_work(root, "A").is_err());
    assert!(!target.join("later.txt").exists());
    assert_eq!(
        std::fs::read_to_string(old.join("later.txt")).unwrap(),
        "retained"
    );
}

#[test]
fn decision_only_recovery_refuses_worker_moves_and_new_uncheckpointed_work() {
    let (tmp, id, request) = setup();
    let root = tmp.path();
    assert!(ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains("worktree changed"));
    assert!(preview_decision_context(root, "A").is_err());
    let preview = reconcile(root, &id, None).unwrap();
    reconcile(root, &id, preview["current_sha256"].as_str()).unwrap();
    ensure_decision_context_ready(root, "A").unwrap();
    let target = root.join(".macc/worktree/worker-01");
    std::fs::write(target.join("new-user-work.txt"), "preserve").unwrap();
    assert!(preview_decision_context(root, "A").is_err());
    assert!(ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains("worktree_dirty_digest"));
    assert_eq!(
        std::fs::read_to_string(target.join("new-user-work.txt")).unwrap(),
        "preserve"
    );
    let _ = request;
}

#[test]
fn resolved_autonomous_decision_refreshes_checkpoint_without_accepting_new_requirements() {
    use crate::coordinator::decisions as dm;
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    let p = dm::Policy {
        enabled: true,
        human_question_min_risk: dm::Consultation::NeverAsk,
        ..Default::default()
    };
    let coordinator = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    coordinator.decisions = Some(p.clone());
    coordinator.reference_branch = Some("main".into());
    coordinator.prd_file = Some("prd.json".into());
    crate::save_canonical_config(&paths, &config).unwrap();
    let registry = crate::coordinator::model::TaskRegistry::from_value(
        &serde_json::from_slice::<Value>(&std::fs::read(root.join("prd.json")).unwrap()).unwrap(),
    )
    .unwrap();
    let mut store = dm::Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("prd.json"), "main", &registry)
        .unwrap();
    let preview = reconcile(root, &id, None).unwrap();
    reconcile(root, &id, preview["current_sha256"].as_str()).unwrap();
    let tasks = vec!["A".into()];
    let initial_revision = restart_revision(root, &tasks).unwrap();
    let request=serde_json::from_value(json!({"idempotency_key":"refresh-test","task_id":"A","kind":"decision","question":"Which equivalent internal label?","context":"Read the task and implementation conventions","investigated":["Read task"],"recommendation":"Use the existing label","risk":"low","impact":{"evidence":["Existing local naming convention"]},"options":[{"id":"existing","label":"Existing label","consequences":["Keep the existing convention"]}],"recommended_option_id":"existing"})).unwrap();
    let d = store
        .submit(&plan, request, "agent:A", "agent", &p)
        .unwrap();
    assert_eq!(d.status, "resolved");
    let detail = reconcile(
        root,
        revision(root, &tasks).unwrap()[0]["id"].as_str().unwrap(),
        None,
    )
    .unwrap();
    assert!(
        detail["diagnostic"]["changed_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("bindings")),
        "{:?}",
        detail["diagnostic"]
    );
    let decision_revision = restart_revision(root, &tasks).unwrap();
    assert_ne!(
        initial_revision, decision_revision,
        "a newly applicable decision renews recovery even before checkpoint reconciliation"
    );
    let (db, _) = db::active(root).unwrap();
    let checkpoint_rows = || {
        let mut query = db.prepare("SELECT id,content_json,content_sha256,validation_state FROM task_checkpoints ORDER BY rowid").unwrap();
        query
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    };
    let before_preview = checkpoint_rows();
    let target = root.join(".macc/worktree/worker-01");
    let source_before = std::fs::read(target.join("worktree.prd.json")).unwrap();
    preview_decision_context(root, "A").unwrap();
    assert_eq!(
        checkpoint_rows(),
        before_preview,
        "preview cannot reconcile, rewrite or invalidate a checkpoint"
    );
    assert_eq!(
        std::fs::read(target.join("worktree.prd.json")).unwrap(),
        source_before
    );
    ensure_decision_context_ready(root, "A").unwrap();
    assert_eq!(
        restart_revision(root, &tasks).unwrap(),
        decision_revision,
        "reconciliation metadata and UUIDs cannot renew the same budget"
    );
    let context = request_for(root, &target);
    let prepared = prepare(root, &context).unwrap();
    assert_eq!(
        restart_revision(root, &tasks).unwrap(),
        decision_revision,
        "regenerating the same invocation context cannot renew the budget"
    );
    let unrelated = serde_json::from_value(json!({"idempotency_key":"unrelated-refresh","task_id":"B","kind":"clarification","question":"Which internal label for B?","context":"Existing naming convention","investigated":["Read B"],"recommendation":"Keep the label","risk":"low","impact":{"evidence":["Local convention"]}})).unwrap();
    let (mut active_store, active_plan) = dm::active_plan(root).unwrap();
    assert_eq!(
        active_store
            .submit(&active_plan, unrelated, "agent:B", "agent", &p)
            .unwrap()
            .status,
        "resolved"
    );
    assert_eq!(
        restart_revision(root, &tasks).unwrap(),
        decision_revision,
        "unrelated decisions and the global epoch cannot renew this task's budget"
    );
    let lease = super::super::tests::claim(root, &context, &prepared);
    std::fs::write(target.join("code.txt"), "new retained development work").unwrap();
    finish(
        root,
        &FinishRequest {
            key: lease.key.clone(),
            phase: "dev".into(),
            result: "interrupted".into(),
            acknowledged: false,
        },
    )
    .unwrap();
    release(root, &lease.key, false).unwrap();
    assert_ne!(
        restart_revision(root, &tasks).unwrap(),
        decision_revision,
        "a checkpoint of actual new work has a distinct recovery budget"
    );
    let prd = root.join("prd.json");
    let original_prd = std::fs::read_to_string(&prd).unwrap();
    std::fs::write(
        &prd,
        original_prd.replace("Validate", "Changed requirement"),
    )
    .unwrap();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    std::fs::write(&prd, original_prd).unwrap();
    let external=serde_json::from_value(json!({"idempotency_key":"external-refresh-test","task_id":"A","kind":"intervention","question":"Connect the unavailable test device","context":"Device connection is unavailable","investigated":["Checked device visibility"],"recommendation":"Connect the device before verification","risk":"low","impact":{"evidence":["No test device visible"]},"intervention":{"action":"Connect test device","inaccessible_reason":"No physical access","expected_result":"Device visible"}})).unwrap();
    let (mut active_store, active_plan) = dm::active_plan(root).unwrap();
    let d = active_store
        .submit(&active_plan, external, "agent:A", "agent", &p)
        .unwrap();
    assert_eq!(d.status, "blocked_external");
    assert_eq!(
        restart_revision(root, &tasks).unwrap(),
        Value::Null,
        "pending intervention must not renew an autonomous recovery budget"
    );
    assert!(preview_decision_context(root, "A").is_err());
    assert!(ensure_decision_context_ready(root, "A")
        .unwrap_err()
        .to_string()
        .contains("unresolved"));
}

#[test]
fn unassigned_task_without_retained_work_restarts_on_the_published_contract() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::config::CanonicalConfig::default();
    config
        .automation
        .coordinator
        .get_or_insert_with(Default::default)
        .reference_branch = Some("main".into());
    crate::save_canonical_config(&paths, &config).unwrap();
    // The worker was released (no assignment) after an invocation that changed
    // nothing; a replan was then published for the task.
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    snapshot.registry.tasks[0].worktree = None;
    storage.save_snapshot(&snapshot).unwrap();
    let prd = root.join("prd.json");
    std::fs::write(
        &prd,
        std::fs::read_to_string(&prd)
            .unwrap()
            .replace("Validate", "Published replan"),
    )
    .unwrap();
    // Diagnostics name the difference with the published contract instead of
    // reporting the stale worker copy as unchanged.
    let preview = reconcile(root, &id, None).unwrap();
    let published = &preview["diagnostic"]["published_contract"];
    assert_eq!(published["differs_from_worker_prd"], true, "{preview}");
    assert!(!published["changed_task_fields"]
        .as_array()
        .unwrap()
        .is_empty());
    let state = |root: &Path| -> String {
        let (db, _) = db::active(root).unwrap();
        db.query_row(
            "SELECT validation_state FROM task_checkpoints WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap()
    };
    // Uncommitted bytes in the old worker are retained work: never retired.
    let old = root.join(".macc/worktree/worker-02");
    std::fs::write(old.join("unfinished.txt"), "retain me").unwrap();
    assert!(!workless::retire(root, "A", true).unwrap());
    assert_ne!(state(root), "retired");
    std::fs::remove_file(old.join("unfinished.txt")).unwrap();
    // A preview reports eligibility without writing.
    assert!(workless::retire(root, "A", false).unwrap());
    assert_ne!(state(root), "retired");
    ensure_task_ready(root, "A").unwrap();
    assert_eq!(state(root), "retired");
    ensure_decision_context_ready(root, "A").unwrap();
    assert!(!has_task_checkpoint(root, "A").unwrap());
    let (db, _) = db::active(root).unwrap();
    let events: i64 = db
        .query_row(
            "SELECT count(*) FROM session_events WHERE event_type='checkpoints_retired'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(events, 1);
    // A fresh dispatch starts from the published contract, with no stale
    // checkpoint to reconcile.
    let worker = root.join(".macc/worktree/worker-01");
    crate::coordinator::helpers::write_worktree_prd_for_task(&prd, "A", &worker).unwrap();
    let resumed = prepare(root, &request_for(root, &worker)).unwrap();
    assert!(resumed.prompt.contains("Published replan"));
}

#[test]
fn committed_task_work_keeps_its_checkpoint() {
    let (tmp, id, _) = setup();
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::config::CanonicalConfig::default();
    config
        .automation
        .coordinator
        .get_or_insert_with(Default::default)
        .reference_branch = Some("main".into());
    crate::save_canonical_config(&paths, &config).unwrap();
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = storage.load_snapshot().unwrap();
    snapshot.registry.tasks[0].worktree = None;
    storage.save_snapshot(&snapshot).unwrap();
    // A commit on the worker branch that the reference does not contain.
    let old = root.join(".macc/worktree/worker-02");
    std::fs::write(old.join("delivered.txt"), "task work").unwrap();
    git(&old, &["add", "delivered.txt"]);
    git(
        &old,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.invalid",
            "commit",
            "-qm",
            "work",
        ],
    );
    assert!(!workless::retire(root, "A", true).unwrap());
    let (db, _) = db::active(root).unwrap();
    let state: String = db
        .query_row(
            "SELECT validation_state FROM task_checkpoints WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(state, "retired");
}

#[path = "development_tests.rs"]
mod development_tests;
