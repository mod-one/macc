use super::*;
use crate::coordinator::decisions::{AnswerInput, AnswerMode, Operation, Patch, Plan, Store};
use crate::coordinator::state::coordinator_state_registry_save;
use serde_json::json;
use sha2::{Digest, Sha256};

fn fixture() -> (tempfile::TempDir, Store, Plan, decisions::Decision) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for args in [
        vec!["init", "-qb", "main"],
        vec!["config", "user.name", "Operator"],
        vec!["config", "user.email", "operator@example.invalid"],
    ] {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let mut config = crate::config::CanonicalConfig::default();
    config.automation.coordinator = Some(CoordinatorConfig {
        prd_files: vec!["a.json".into()],
        reference_branch: Some("main".into()),
        decisions: Some(decisions::Policy {
            enabled: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    config
        .automation
        .supervisor
        .get_or_insert_with(Default::default)
        .auto_restart = true;
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
    let graph = json!({"tasks":[{"id":"A","title":"Implement feasible work"}]});
    let bytes = serde_json::to_vec_pretty(&graph).unwrap();
    std::fs::write(root.join("a.json"), &bytes).unwrap();
    commit_base(root, &["a.json"]);
    let mut registry = TaskRegistry::from_value(&graph).unwrap();
    registry.tasks[0].state = "blocked".into();
    let mut store = Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("a.json"), "main", &registry)
        .unwrap();
    registry
        .extra
        .insert("decision_plan_id".into(), json!(plan.id));
    let patch = Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: "defer-verification".into(),
        reason: "Preserve verification as future work".into(),
        decision_refs: vec![],
        metadata_changes: Default::default(),
        operations: vec![Operation::AddTask {
            task: json!({"id":"VERIFY", "title":"Deferred supported-host verification", "dependencies":["A"]}),
        }],
    };
    let request = serde_json::from_value(json!({
        "idempotency_key":"replan", "task_id":"A", "kind":"decision", "risk":"high",
        "question":"Defer unavailable host verification and continue implementation?",
        "investigated":["Required host unavailable"], "recommendation":"Keep verification as future work",
        "recommended_option_id":"apply", "options":[{"id":"apply","label":"Apply exact revised plan"}],
        "proposed_patch":patch
    })).unwrap();
    let decision = store
        .submit(
            &plan,
            request,
            "agent:A",
            "agent",
            &decisions::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(decision.status, "pending_human");
    registry.tasks[0]
        .task_runtime
        .extra
        .insert("decision_wait".into(), json!(decision.id));
    coordinator_state_registry_save(root, &Default::default(), &registry.to_value().unwrap())
        .unwrap();
    save(
        root,
        &Progress {
            entries: vec![Entry {
                path: "a.json".into(),
                fingerprint: format!("{:x}", Sha256::digest(&bytes)),
                task_ids: vec!["A".into()],
            }],
            status: "blocked".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!super::super::wake::arm_blocked_run(
        &ProjectPaths::from_root(root),
        config.automation.coordinator.as_ref().unwrap(),
        &load(root).unwrap().entries[0],
        &mut BTreeSet::new()
    )
    .unwrap());
    (temp, store, plan, decision)
}

fn approve(root: &Path, store: &mut Store, decision: &decisions::Decision) -> Plan {
    let result = store
        .answer_details(
            &decision.id,
            decision.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Structured),
                option: Some("apply".into()),
                text: "Approve this exact plan; verification remains unperformed".into(),
                apply_patch: true,
                ..Default::default()
            },
            "Operator",
            &decisions::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(result.status, "resolved");
    assert!(result.resolution.unwrap().patch_applied);
    store.plan(&decision.plan_id).unwrap()
}

#[test]
fn approved_replan_rebinds_stopped_queue_wake_only_after_native_projection() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let old = Wake::load(root).unwrap().unwrap();
    let revised = approve(root, &mut store, &decision);
    assert_eq!(revised.graph_version, plan.graph_version + 1);
    assert!(
        super::super::wake::eligible_wake(root).unwrap().is_none(),
        "a committed answer is not yet a projected graph"
    );
    store.project_selected(root, Some(&plan.id)).unwrap();
    let wake = super::super::wake::eligible_wake(root)
        .unwrap()
        .expect("authorized projection must preserve automatic wake");
    assert_ne!(wake.entry.fingerprint, old.entry.fingerprint);
    assert_eq!(wake.entry.task_ids, vec!["A", "VERIFY"]);
    assert_eq!(wake.entry, load(root).unwrap().entries[0]);
    assert_eq!(wake.decisions, old.decisions);
    assert!(!wake.operator_requested);
    assert_eq!(
        wake.projection.as_ref().unwrap().graph_version,
        revised.graph_version
    );
    assert_eq!(
        decisions::registry(root).unwrap().tasks[0].state,
        "blocked",
        "projection itself must not requeue retained work"
    );
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert!(Wake::load(root).unwrap().as_ref() == Some(&wake));
}

#[test]
fn interrupted_ticket_first_projection_is_inert_and_native_replay_finishes_it() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let previous = load(root).unwrap().entries[0].clone();
    let revised = approve(root, &mut store, &decision);
    let bytes = serde_json::to_vec_pretty(&revised.graph).unwrap();
    let projected = Entry {
        path: previous.path.clone(),
        fingerprint: format!("{:x}", Sha256::digest(&bytes)),
        task_ids: vec!["A".into(), "VERIFY".into()],
    };
    std::fs::write(root.join("a.json"), &bytes).unwrap();
    reconcile_projected_wake(root, &revised, &previous, &projected).unwrap();
    assert!(!projection_acknowledged(root, &Wake::load(root).unwrap().unwrap()).unwrap());
    assert!(super::super::wake::eligible_wake(root).unwrap().is_none());
    // Simulate process loss after queue save but before the SQLite ACK as well.
    crate::prd_queue::plan_registry::project_registry(root, &revised, &bytes).unwrap();
    assert!(super::super::wake::eligible_wake(root).unwrap().is_none());
    drop(store);
    Store::open(root)
        .unwrap()
        .project_selected(root, Some(&plan.id))
        .unwrap();
    assert!(super::super::wake::eligible_wake(root).unwrap().is_some());
}

#[test]
fn unrelated_stale_ticket_is_not_repaired_by_an_approved_projection() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let mut stale = Wake::load(root).unwrap().unwrap();
    stale.entry.fingerprint = "another-run-or-manual-edit".into();
    stale.save(&ProjectPaths::from_root(root)).unwrap();
    approve(root, &mut store, &decision);
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert!(Wake::load(root).unwrap().as_ref() == Some(&stale));
    assert!(super::super::wake::wake_after_decision(root)
        .unwrap()
        .is_none());
}

#[test]
fn cancellation_and_disabled_auto_restart_are_not_overridden_by_projection() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    approve(root, &mut store, &decision);
    let paths = ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config.automation.supervisor.as_mut().unwrap().auto_restart = false;
    std::fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert!(projection_acknowledged(root, &Wake::load(root).unwrap().unwrap()).unwrap());
    assert!(super::super::wake::wake_after_decision(root)
        .unwrap()
        .is_none());
    super::super::wake::cancel_wait(root).unwrap();
    let current = store.plan(&plan.id).unwrap();
    let bytes = std::fs::read(root.join("a.json")).unwrap();
    crate::prd_queue::plan_registry::project_registry(root, &current, &bytes).unwrap();
    assert!(Wake::load(root).unwrap().is_none());
}

#[test]
fn operator_stop_and_reference_change_keep_the_reconciled_ticket_inert() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    approve(root, &mut store, &decision);
    let mut progress = load(root).unwrap();
    progress.status = "stopped_by_user".into();
    save(root, &progress).unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert!(super::super::wake::eligible_wake(root).unwrap().is_none());
    progress = load(root).unwrap();
    progress.status = "blocked".into();
    save(root, &progress).unwrap();
    let paths = ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .reference_branch = Some("other".into());
    std::fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    assert!(super::super::wake::eligible_wake(root).unwrap().is_none());
}

#[test]
fn retained_revision_wakes_another_waiting_prd_only_after_native_projection() {
    verify_retained_wake(true);
}

#[test]
fn retained_answer_wakes_queue_when_active_prd_has_no_decision() {
    verify_retained_wake(false);
}

fn verify_retained_wake(active_has_decision: bool) {
    let (temp, mut store, retained_plan, decision) = fixture();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let mut graph = json!({"tasks":[{"id":"B", "title":"Other independent PRD"}]});
    if !active_has_decision {
        graph["tasks"][0]["blocked_on_external"] = json!({
            "reason":"Lab unavailable", "clears_when":"Test runner available", "tracking_id":"LAB"
        });
    }
    let bytes = serde_json::to_vec_pretty(&graph).unwrap();
    std::fs::write(root.join("b.json"), &bytes).unwrap();
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .prd_files
        .push("b.json".into());
    std::fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    let cfg = config.automation.coordinator.as_ref().unwrap();
    let mut active = TaskRegistry::from_value(&graph).unwrap();
    let active_plan = store
        .ensure_plan(root, Path::new("b.json"), "main", &active)
        .unwrap();
    active
        .extra
        .insert("decision_plan_id".into(), json!(active_plan.id));
    let request = serde_json::from_value(json!({
        "idempotency_key":"unavailable-b", "task_id":"B", "kind":"intervention",
        "question":"Provide the supported environment?", "investigated":["Required version unavailable"],
        "recommendation":"Provide environment", "impact":{"evidence":["Unavailable host"]},
        "intervention":{"action":"Provide environment", "inaccessible_reason":"No host provisioning access", "expected_result":"Report availability"}
    })).unwrap();
    let waiting = store
        .submit(
            &active_plan,
            request,
            "agent:B",
            "agent",
            &decisions::policy(root).unwrap(),
        )
        .unwrap();
    let waiting = store
        .answer_details(
            &waiting.id,
            waiting.version,
            &AnswerInput {
                text: "Use the available environment; propose revised verification obligations."
                    .into(),
                ..Default::default()
            },
            "Operator",
            &decisions::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(waiting.status, "awaiting_supervisor");
    active.tasks[0].state = "blocked".into();
    active.tasks[0]
        .task_runtime
        .extra
        .insert("decision_wait".into(), json!(waiting.id));
    if !active_has_decision {
        active.tasks[0].task_runtime.extra.clear();
        active.tasks[0]
            .task_runtime
            .set_last_error_details("E904", "external", "Lab unavailable");
    }
    let mut progress = load(root).unwrap();
    progress.entries.push(Entry {
        path: "b.json".into(),
        fingerprint: format!("{:x}", Sha256::digest(&bytes)),
        task_ids: vec!["B".into()],
    });
    let retained = decisions::registry(root).unwrap();
    continuity::switch(&paths, cfg, &mut progress, retained, 1, true).unwrap();
    coordinator_state_registry_save(root, &Default::default(), &active.to_value().unwrap())
        .unwrap();
    active = decisions::registry(root).unwrap();
    super::super::wake::cancel_wait(root).unwrap();
    assert!(!super::super::wake::arm_blocked_run(
        &paths,
        cfg,
        &progress.entries[1],
        &mut BTreeSet::new()
    )
    .unwrap());
    let original_wake = Wake::load(root).unwrap().unwrap();

    approve(root, &mut store, &decision);
    assert_eq!(
        continuity::decision_ready(root, &load(root).unwrap(), &active, "main").unwrap(),
        None
    );
    assert!(super::super::wake::eligible_wake(root).unwrap().is_none());
    store
        .project_selected(root, Some(&retained_plan.id))
        .unwrap();
    let mut after_projection = decisions::registry(root).unwrap();
    // Snapshot read time is not task state; preserve every execution-field assertion.
    after_projection.updated_at = active.updated_at.clone();
    assert_eq!(
        after_projection, active,
        "projection must not swap active PRDs"
    );
    assert!(
        Wake::load(root).unwrap().as_ref() == Some(&original_wake),
        "the other PRD's wake must not be relabelled"
    );
    assert!(super::super::wake::eligible_wake(root).unwrap().is_some());
    let mut progress = load(root).unwrap();
    assert!(super::super::wake::arm_blocked_run(
        &paths,
        cfg,
        &progress.entries[1],
        &mut BTreeSet::new()
    )
    .unwrap());
    let target = continuity::decision_ready(root, &progress, &active, "main")
        .unwrap()
        .unwrap();
    assert_eq!(target, 0);
    assert!(progress.continuity.parked[&0].find_task("VERIFY").is_some());

    // The native queue transition, not projection, installs the retained runtime.
    continuity::switch(&paths, cfg, &mut progress, active.clone(), target, true).unwrap();
    let restored = decisions::registry(root).unwrap();
    assert_eq!(restored.extra["decision_plan_id"], retained_plan.id);
    assert_eq!(restored.find_task("A").unwrap().state, "blocked");
    assert_eq!(restored.find_task("VERIFY").unwrap().state, "todo");
    assert_eq!(load(root).unwrap().continuity.parked[&1], active);
}

fn git(root: &Path, args: &[&str]) {
    let output = crate::git::run_git_output_mapped(root, args, "test").unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_base(root: &Path, tracked: &[&str]) {
    std::fs::write(root.join(".gitignore"), "/.macc/\n").unwrap();
    git(root, &["add", ".gitignore"]);
    if !tracked.is_empty() {
        git(root, &[&["add", "--"][..], tracked].concat());
    }
    git(root, &["commit", "-qm", "base"]);
}

#[test]
fn decision_projection_passes_git_preflight_and_user_edits_keep_the_wake() {
    use crate::coordinator::preflight::{
        inspect_reference_branch_preflight, ReferencePreflightStatus,
    };
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let inspect = || inspect_reference_branch_preflight(root, "main", &Default::default()).unwrap();
    approve(root, &mut store, &decision);
    store.project_selected(root, Some(&plan.id)).unwrap();
    let file = root.join("a.json");
    let bytes = std::fs::read(&file).unwrap();
    assert_eq!(inspect().status, ReferencePreflightStatus::Clean);
    assert!(crate::git::status_porcelain_v1(root, true)
        .unwrap()
        .is_empty());
    assert!(super::super::wake::eligible_wake(root).unwrap().is_some());

    let other = root.join("other -> a.json");
    std::fs::write(&other, &bytes).unwrap();
    let blocked = super::super::wake::wake_after_decision(root)
        .unwrap_err()
        .to_string();
    assert!(
        blocked.contains("E702") && blocked.contains("other -> a.json"),
        "{blocked}"
    );
    assert!(Wake::load(root).unwrap().is_some());
    std::fs::remove_file(other).unwrap();

    let mut edited = bytes.clone();
    edited.push(b'\n');
    std::fs::write(&file, edited).unwrap();
    assert_eq!(inspect().status, ReferencePreflightStatus::Dirty);
    git(root, &["add", "--", "a.json"]);
    std::fs::write(&file, bytes).unwrap();
    assert_eq!(inspect().status, ReferencePreflightStatus::Dirty);
    git(root, &["reset", "-q", "HEAD", "--", "a.json"]);
    assert_eq!(inspect().status, ReferencePreflightStatus::Clean);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(inspect().status, ReferencePreflightStatus::Dirty);
    }
}

#[test]
fn approving_a_graph_already_on_disk_does_not_claim_a_user_edit() {
    use crate::coordinator::preflight::{
        inspect_reference_branch_preflight, ReferencePreflightStatus,
    };
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let revised = approve(root, &mut store, &decision);
    std::fs::write(
        root.join("a.json"),
        serde_json::to_vec_pretty(&revised.graph).unwrap(),
    )
    .unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert_eq!(
        inspect_reference_branch_preflight(root, "main", &Default::default())
            .unwrap()
            .status,
        ReferencePreflightStatus::Dirty
    );
}

#[test]
fn projection_preserves_an_existing_untracked_prd_and_publishes_a_new_file() {
    for created in [false, true] {
        let (temp, mut store, plan, decision) = fixture();
        let root = temp.path();
        git(root, &["rm", "--cached", "a.json"]);
        git(root, &["commit", "-qm", "Stop tracking PRD"]);
        if created {
            std::fs::remove_file(root.join("a.json")).unwrap();
            store.project_selected(root, Some(&plan.id)).unwrap();
        }
        let revised = approve(root, &mut store, &decision);
        let projected = store.project_selected(root, Some(&plan.id));
        if created {
            projected.unwrap();
            let content =
                crate::git::run_git_output_mapped(root, &["show", "main:a.json"], "test").unwrap();
            assert_eq!(
                content.stdout,
                serde_json::to_vec_pretty(&revised.graph).unwrap()
            );
        } else {
            assert!(projected.unwrap_err().to_string().contains("Git baseline"));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(
                    &std::fs::read(root.join("a.json")).unwrap()
                )
                .unwrap(),
                plan.graph
            );
        }
    }
}

#[test]
fn editor_commit_survives_blocked_merge_and_replay_on_an_advanced_reference() {
    let (temp, mut store, plan, decision) = fixture();
    let root = temp.path();
    let file = root.join("a.json");
    let original = std::fs::read(&file).unwrap();
    let base = crate::git::head_commit(root).unwrap();
    let revised = approve(root, &mut store, &decision);

    // Independent index change blocks publication while the source still
    // matches the accepted graph. Neither index entry may enter the PRD commit.
    std::fs::write(&file, b"staged operator version").unwrap();
    std::fs::write(root.join("notes"), "operator work").unwrap();
    git(root, &["add", "notes", "a.json"]);
    std::fs::write(&file, &original).unwrap();
    let failed = store.project_selected(root, Some(&plan.id)).unwrap_err();
    assert!(failed.to_string().contains("retained"), "{failed}");
    assert_eq!(crate::git::head_commit(root).unwrap(), base);
    assert_eq!(std::fs::read(&file).unwrap(), original);
    assert!(store.plan(&plan.id).unwrap().projected_version < revised.graph_version);

    let refs = crate::git::run_git_output_mapped(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/macc/prd/",
        ],
        "editor branch",
    )
    .unwrap();
    let branch = std::str::from_utf8(&refs.stdout).unwrap().trim();
    let editors = crate::git::worktrees_for_branch(root, branch).unwrap();
    assert_eq!(editors.len(), 1);
    assert!(editors[0].starts_with(root.join(".macc/worktree")));
    let sha = crate::git::head_commit(&editors[0]).unwrap();
    let diff = crate::git::run_git_output_mapped(
        root,
        &["diff", "--name-only", &base, &sha],
        "check editor commit",
    )
    .unwrap();
    assert_eq!(diff.stdout, b"a.json\n");
    git(root, &["reset", "-q", "HEAD", "--", "a.json"]);
    git(root, &["commit", "-qm", "Independent work on reference"]);
    drop(store);
    let mut store = Store::open(root).unwrap();
    // A task can already own integration scratch when it checks its decision receipt.
    let _task_merge =
        crate::coordinator::integration::IntegrationWorktree::acquire(root, "main").unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    let published = crate::git::head_commit(root).unwrap();
    assert!(crate::git::merge_base_is_ancestor(root, &sha, &published).unwrap());
    assert_eq!(
        std::fs::read(file).unwrap(),
        serde_json::to_vec_pretty(&revised.graph).unwrap()
    );
    assert_eq!(std::fs::read(root.join("notes")).unwrap(), b"operator work");
    assert!(store
        .events(&plan.id)
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "graph.projection.rebuilt" && e["payload"]["git_commit"] == sha));
    store.project_selected(root, Some(&plan.id)).unwrap();
    assert_eq!(crate::git::head_commit(root).unwrap(), published);
}

#[test]
fn publication_updates_the_reference_and_preserves_a_different_primary_branch() {
    for linked in [false, true] {
        let (temp, mut store, plan, decision) = fixture();
        let root = temp.path();
        let revised = approve(root, &mut store, &decision);
        git(root, &["switch", "-qc", "operator"]);
        let holder = root.join(".macc/worktree/reference");
        if linked {
            git(root, &["worktree", "add", holder.to_str().unwrap(), "main"]);
        }
        let base = crate::git::head_commit(root).unwrap();
        std::fs::write(root.join("a.json"), b"operator's unfinished edit").unwrap();
        store.project_selected(root, Some(&plan.id)).unwrap();

        assert_eq!(crate::git::head_commit(root).unwrap(), base);
        assert_eq!(
            std::fs::read(root.join("a.json")).unwrap(),
            b"operator's unfinished edit"
        );
        let expected = serde_json::to_vec_pretty(&revised.graph).unwrap();
        let published =
            crate::git::run_git_output_mapped(root, &["show", "main:a.json"], "reference PRD")
                .unwrap();
        assert_eq!(published.stdout, expected);
        if linked {
            assert_eq!(std::fs::read(holder.join("a.json")).unwrap(), expected);
        }
    }
}
