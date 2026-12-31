use super::*;
use crate::coordinator::decisions::{Operation, Patch, Store};
use crate::prd_queue::save;
use std::collections::BTreeMap;

mod approval;
mod future_dependencies;

#[test]
fn queue_preparation_without_git_or_decisions_preserves_ordinary_progress() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("prd.json"), r#"{"tasks":[{"id":"A"}]}"#).unwrap();
    let progress = Progress {
        entries: crate::prd_queue::validate(temp.path(), &["prd.json".into()]).unwrap(),
        next: 1,
        status: "completed".into(),
        ..Default::default()
    };
    save(temp.path(), &progress).unwrap();
    let saved = load(temp.path()).unwrap();
    assert_eq!(saved.next, progress.next);
    assert_eq!(saved.entries, progress.entries);
    assert_eq!(saved.status, progress.status);
}

fn fixture() -> (tempfile::TempDir, Store, Plan, Plan) {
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
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    let mut config = CanonicalConfig::default();
    config.automation.coordinator = Some(crate::config::CoordinatorConfig {
        prd_files: vec!["a.json".into(), "b.json".into()],
        reference_branch: Some("main".into()),
        decisions: Some(dm::Policy {
            enabled: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
    let mut store = Store::open(root).unwrap();
    let mut plans = Vec::new();
    let mut registries = Vec::new();
    let mut entries = Vec::new();
    // Deliberately model colliding legacy task IDs. A graph must not borrow the
    // other PRD's history even though new queue imports reject these duplicates.
    for (file, title, state) in [
        ("a.json", "Retained contract", "blocked"),
        ("b.json", "Active contract", "merged"),
    ] {
        let graph = json!({"tasks":[{"id":"T", "title":title}]});
        let bytes = serde_json::to_vec_pretty(&graph).unwrap();
        std::fs::write(root.join(file), &bytes).unwrap();
        let mut registry = TaskRegistry::from_value(&graph).unwrap();
        registry.tasks[0].state = state.into();
        registry.tasks[0].task_runtime.last_error = Some(format!("{file} original blocker"));
        let plan = store
            .ensure_plan(root, Path::new(file), "main", &registry)
            .unwrap();
        registry
            .extra
            .insert("decision_plan_id".into(), json!(plan.id));
        entries.push(super::super::Entry {
            path: file.into(),
            fingerprint: format!("{:x}", Sha256::digest(&bytes)),
            task_ids: vec!["T".into()],
        });
        plans.push(plan);
        registries.push(registry);
    }
    for args in [
        vec!["add", "a.json", "b.json"],
        vec!["commit", "-qm", "Initial PRDs"],
    ] {
        assert!(crate::git::run_git_output_mapped(root, &args, "fixture")
            .unwrap()
            .status
            .success());
    }
    let mut progress = Progress {
        entries,
        next: 1,
        status: "running".into(),
        ..Default::default()
    };
    progress.continuity.parked.insert(0, registries[0].clone());
    save(root, &progress).unwrap();
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &BTreeMap::new(),
        &registries[1].to_value().unwrap(),
    )
    .unwrap();
    let b = plans.pop().unwrap();
    let a = plans.pop().unwrap();
    (temp, store, a, b)
}

fn patch(plan: &Plan) -> Patch {
    Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: "retained-change".into(),
        reason: "Preserve unavailable checks as future work".into(),
        decision_refs: vec![],
        metadata_changes: BTreeMap::new(),
        operations: vec![Operation::UpdateTask {
            task_id: "T".into(),
            changes: BTreeMap::from([("title".into(), json!("Reconciled retained contract"))]),
        }],
    }
}

fn assert_registry_unchanged(mut actual: TaskRegistry, expected: &TaskRegistry) {
    // The reader refreshes this snapshot timestamp; all task/runtime data must match.
    actual.updated_at = expected.updated_at.clone();
    assert_eq!(&actual, expected);
}

#[test]
fn exact_plan_selection_ignores_colliding_active_tasks_without_swapping() {
    let (temp, store, retained, active) = fixture();
    let root = temp.path();
    let before = dm::registry(root).unwrap();
    assert_eq!(
        registry_for_plan(root, &retained).unwrap().tasks[0].state,
        "blocked"
    );
    assert_eq!(
        registry_for_plan(root, &active).unwrap().tasks[0].state,
        "merged"
    );
    let preview = store.graph_preview(&retained, &patch(&retained)).unwrap();
    assert_eq!(
        preview["proposed"]["tasks"][0]["title"],
        "Reconciled retained contract"
    );
    assert_registry_unchanged(dm::registry(root).unwrap(), &before);
    assert_eq!(load(root).unwrap().next, 1);
}

#[test]
fn retained_merged_or_live_tasks_cannot_be_edited_using_active_registry() {
    let (temp, store, plan, _) = fixture();
    let root = temp.path();
    for (state, pid) in [
        ("merged", None),
        ("blocked", Some(std::process::id() as i64)),
    ] {
        let mut progress = load(root).unwrap();
        let task = &mut progress.continuity.parked.get_mut(&0).unwrap().tasks[0];
        task.state = state.into();
        task.task_runtime.pid = pid;
        save(root, &progress).unwrap();
        assert!(store
            .preview_patch(&plan, &patch(&plan), &dm::registry(root).unwrap())
            .is_err());
    }
}

#[test]
fn foreign_dependency_credit_is_not_borrowed_by_retained_patch() {
    let (temp, store, plan, _) = fixture();
    let mut foreign = dm::registry(temp.path()).unwrap();
    foreign.external_merged_task_ids.insert("FOREIGN".into());
    let mut proposed = patch(&plan);
    proposed.operations = vec![Operation::AddDependency {
        task_id: "T".into(),
        depends_on: "FOREIGN".into(),
    }];
    assert!(store.preview_patch(&plan, &proposed, &foreign).is_err());
}

#[test]
fn source_or_reference_drift_is_rejected_without_registry_mutation() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let mut wrong = plan.clone();
    wrong.reference_branch = "another-reference".into();
    assert!(registry_for_plan(root, &wrong).is_err());
    wrong = plan.clone();
    wrong.source = "b.json".into();
    assert!(registry_for_plan(root, &wrong).is_err());
    std::fs::write(
        root.join("a.json"),
        r#"{"tasks":[{"id":"T","title":"Unreviewed source edit"}]}"#,
    )
    .unwrap();
    assert!(registry_for_plan(root, &plan)
        .unwrap_err()
        .to_string()
        .contains("source drift"));
    assert!(store
        .apply_patch(&plan.id, &patch(&plan), &active, "Operator")
        .is_err());
    assert_eq!(store.plan(&plan.id).unwrap().graph_version, 1);
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
}

#[test]
fn projection_updates_retained_definitions_and_queue_without_clearing_runtime() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let mut progress = load(root).unwrap();
    let task = &mut progress.continuity.parked.get_mut(&0).unwrap().tasks[0];
    task.extra
        .insert("change_scope".into(), json!({"write":["old"]}));
    task.extra.insert("custom".into(), json!({"old":1}));
    task.task_runtime
        .extra
        .insert("custom".into(), json!({"checkpoint":2}));
    save(root, &progress).unwrap();
    let previous = load(root).unwrap().continuity.parked.remove(&0).unwrap();
    let mut proposed = patch(&plan);
    proposed.operations.push(Operation::AddTask { task: json!({"id":"DEFERRED", "title":"Run supported-environment checks", "dependencies":["T"]}) });
    let changed = store
        .apply_patch(&plan.id, &proposed, &active, "Operator")
        .unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    let projected = load(root).unwrap();
    assert_eq!(
        projected.continuity.parked[&0].tasks[0].title.as_deref(),
        Some("Reconciled retained contract"),
        "Native outbox projection must update the retained runtime before acknowledging application"
    );
    let projected_bytes = std::fs::read(root.join("a.json")).unwrap();
    // Replaying the hook remains idempotent and never installs another registry.
    project_registry(root, &changed, &projected_bytes).unwrap();
    project_registry(root, &changed, &projected_bytes).unwrap();
    let progress = load(root).unwrap();
    let registry = &progress.continuity.parked[&0];
    assert_eq!(
        registry.tasks[0].title.as_deref(),
        Some("Reconciled retained contract")
    );
    assert!(registry.tasks[0].extra.is_empty());
    assert_eq!(
        registry.tasks[0].task_runtime.extra["custom"],
        json!({"checkpoint":2})
    );
    assert_eq!(registry.tasks[0].state, "blocked");
    assert_eq!(
        registry.tasks[0].task_runtime,
        previous.tasks[0].task_runtime
    );
    assert_eq!(registry.find_task("DEFERRED").unwrap().state, "todo");
    assert_eq!(progress.entries[0].task_ids, vec!["T", "DEFERRED"]);
    assert_eq!(
        progress.entries[0].fingerprint,
        format!("{:x}", Sha256::digest(&projected_bytes))
    );
    assert_eq!(progress.next, 1);
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
}

#[test]
fn missing_or_foreign_retained_identity_never_falls_back_to_active_tasks() {
    let (temp, _, plan, _) = fixture();
    let root = temp.path();
    for owner in [None, Some("another-plan")] {
        let mut progress = load(root).unwrap();
        let registry = progress.continuity.parked.get_mut(&0).unwrap();
        registry.extra.remove("decision_plan_id");
        if let Some(owner) = owner {
            registry
                .extra
                .insert("decision_plan_id".into(), json!(owner));
        }
        save(root, &progress).unwrap();
        assert!(registry_for_plan(root, &plan).is_err());
    }
}

#[test]
fn native_projection_is_not_acknowledged_until_retained_runtime_can_be_updated() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let changed = store
        .apply_patch(&plan.id, &patch(&plan), &active, "Operator")
        .unwrap();
    let mut progress = load(root).unwrap();
    let before = progress.entries[0].clone();
    progress
        .continuity
        .parked
        .get_mut(&0)
        .unwrap()
        .extra
        .insert("decision_plan_id".into(), json!("foreign"));
    save(root, &progress).unwrap();
    assert!(store.project_selected(root, Some(&plan.id)).is_err());
    assert!(store.plan(&plan.id).unwrap().projected_version < changed.graph_version);
    assert_eq!(load(root).unwrap().entries[0], before);
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
    progress
        .continuity
        .parked
        .get_mut(&0)
        .unwrap()
        .extra
        .insert("decision_plan_id".into(), json!(plan.id));
    save(root, &progress).unwrap();
    drop(store);
    let mut reopened = Store::open(root).unwrap();
    reopened.project_selected(root, Some(&plan.id)).unwrap();
    assert_eq!(
        reopened.plan(&plan.id).unwrap().projected_version,
        changed.graph_version
    );
    assert_eq!(
        load(root).unwrap().continuity.parked[&0].tasks[0]
            .title
            .as_deref(),
        Some("Reconciled retained contract")
    );
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
}

#[test]
fn untagged_active_runtime_requires_matching_source_and_reference() {
    let (temp, _, retained, active) = fixture();
    let root = temp.path();
    let mut runtime = dm::registry(root).unwrap();
    runtime.extra.remove("decision_plan_id");
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &BTreeMap::new(),
        &runtime.to_value().unwrap(),
    )
    .unwrap();
    assert_registry_unchanged(registry_for_plan(root, &active).unwrap(), &runtime);
    assert_eq!(
        registry_for_plan(root, &retained).unwrap().tasks[0].state,
        "blocked"
    );
}

#[test]
fn supervisor_wait_keeps_independent_prds_available_without_early_restore() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let policy = dm::policy(root).unwrap();
    let request = serde_json::from_value(json!({
        "idempotency_key":"reconcile-environment", "task_id":"T", "kind":"intervention",
        "question":"Provide the supported environment?", "investigated":["Required version unavailable"],
        "recommendation":"Provide environment", "impact":{"evidence":["Unavailable host"]},
        "intervention":{"action":"Provide environment", "inaccessible_reason":"No host provisioning access", "expected_result":"Report availability"}
    })).unwrap();
    let request = store
        .submit(&plan, request, "agent:T", "agent", &policy)
        .unwrap();
    let decision = store
        .answer_details(
            &request.id,
            request.version,
            &dm::AnswerInput {
                text: "Use the available environment; defer checks and continue independent work."
                    .into(),
                ..Default::default()
            },
            "Operator",
            &policy,
        )
        .unwrap();
    assert_eq!(decision.status, "awaiting_supervisor");
    let mut progress = load(root).unwrap();
    let mut retained = progress.continuity.parked[&0].clone();
    retained.tasks[0]
        .task_runtime
        .extra
        .insert("decision_wait".into(), json!(decision.id));
    progress.continuity.parked.insert(0, retained.clone());
    assert_eq!(
        super::super::continuity::decision_ready(root, &progress, &TaskRegistry::default(), "main")
            .unwrap(),
        None
    );
    progress.next = 0;
    assert!(super::super::continuity::parkable(root, &progress, &retained).unwrap());
    assert_eq!(
        super::super::continuity::next_ready(root, &progress, &retained).unwrap(),
        Some(1)
    );
    let mut effects = decision.clone();
    effects.status = "awaiting_effects".into();
    assert!(super::super::continuity::unavailable(&effects));
}

fn patch_with_deferred_check(plan: &Plan) -> Patch {
    let mut proposed = patch(plan);
    proposed.operations.push(Operation::AddTask {
        task: json!({"id":"DEFERRED", "title":"Run supported-environment checks", "dependencies":["T"]}),
    });
    proposed
}

#[test]
fn stale_owner_save_after_native_projection_preserves_contracts_and_newer_runtime() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let mut owner = load(root).unwrap();
    let task = &mut owner.continuity.parked.get_mut(&0).unwrap().tasks[0];
    task.task_runtime.claim_id = Some("retained-claim".into());
    task.task_runtime.branch = Some("ai/retained".into());
    task.task_runtime.attempt = Some(2);
    task.task_runtime.last_error = Some("Newer owner diagnostic; preserve it".into());
    let owner_runtime = task.task_runtime.clone();
    owner.status = "paused".into();
    owner.reason = Some("Operator pause after independent work".into());
    // The coordinator's lifetime lock must not prevent short publication writes.
    let _coordinator = crate::fs_lock::AdvisoryLock::acquire(
        &root.join(".macc/state/prd-queue.lock"),
        std::time::Duration::ZERO,
        "test coordinator",
    )
    .unwrap();
    store
        .apply_patch(
            &plan.id,
            &patch_with_deferred_check(&plan),
            &active,
            "Operator",
        )
        .unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    let published = load(root).unwrap();
    assert_ne!(owner.entries[0], published.entries[0]);

    save(root, &owner).unwrap();
    let saved = load(root).unwrap();
    assert_eq!(saved.entries[0], published.entries[0]);
    assert_eq!(saved.next, owner.next);
    assert_eq!(saved.status, owner.status);
    assert_eq!(saved.reason, owner.reason);
    let retained = &saved.continuity.parked[&0];
    assert_eq!(
        retained.tasks[0].title.as_deref(),
        Some("Reconciled retained contract")
    );
    assert_eq!(retained.tasks[0].state, "blocked");
    assert_eq!(retained.tasks[0].task_runtime, owner_runtime);
    assert_eq!(retained.find_task("DEFERRED").unwrap().state, "todo");
    assert!(
        owner.continuity.parked[&0].find_task("DEFERRED").is_none(),
        "save must refresh a clone, not the caller's snapshot"
    );
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
}

#[test]
fn stale_owner_switch_back_installs_revised_contract_and_deferred_verification() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let config = configuration(root).unwrap();
    let active = dm::registry(root).unwrap();
    let mut stale_owner = load(root).unwrap();
    let runtime = &mut stale_owner.continuity.parked.get_mut(&0).unwrap().tasks[0].task_runtime;
    runtime.claim_id = Some("retained-switch-claim".into());
    runtime.branch = Some("ai/retained-switch".into());
    runtime.last_error = Some("Owner diagnostic retained across restoration".into());
    let retained_runtime = runtime.clone();
    store
        .apply_patch(
            &plan.id,
            &patch_with_deferred_check(&plan),
            &active,
            "Operator",
        )
        .unwrap();
    store.project_selected(root, Some(&plan.id)).unwrap();
    let published_entry = load(root).unwrap().entries[0].clone();
    assert_ne!(stale_owner.entries[0], published_entry);
    assert_eq!(
        stale_owner.continuity.parked[&0].tasks[0].title.as_deref(),
        Some("Retained contract")
    );
    assert!(stale_owner.continuity.parked[&0]
        .find_task("DEFERRED")
        .is_none());
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);

    // Do not reload the owner snapshot: the native transition must refresh the
    // in-memory retained registry before installing it, not just its disk copy.
    super::super::continuity::switch(
        &paths,
        config.automation.coordinator.as_ref().unwrap(),
        &mut stale_owner,
        active,
        0,
        false,
    )
    .unwrap();

    let installed = dm::registry(root).unwrap();
    assert_eq!(installed.extra["decision_plan_id"], plan.id);
    let task = installed.find_task("T").unwrap();
    assert_eq!(task.title.as_deref(), Some("Reconciled retained contract"));
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime, retained_runtime);
    let verification = installed.find_task("DEFERRED").unwrap();
    assert_eq!(
        verification.title.as_deref(),
        Some("Run supported-environment checks")
    );
    assert_eq!(verification.dependencies, vec!["T"]);
    assert_eq!(verification.state, "todo");
    assert_eq!(
        verification.task_runtime,
        crate::coordinator::model::TaskRuntime::default()
    );
    assert_eq!(stale_owner.next, 0);
    assert_eq!(stale_owner.entries[0], published_entry);
    let saved = load(root).unwrap();
    assert_eq!(saved.next, 0);
    assert_eq!(saved.entries[0], published_entry);
    assert!(!saved.continuity.is_switching());
    assert!(!saved.continuity.parked.contains_key(&0));
}

#[test]
fn native_projection_after_owner_switch_preserves_latest_cursor_and_runtime() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let active = dm::registry(root).unwrap();
    let mut owner = load(root).unwrap();
    let bytes =
        serde_json::to_vec_pretty(&json!({"tasks":[{"id":"C", "title":"Independent follow-up"}]}))
            .unwrap();
    std::fs::write(root.join("c.json"), &bytes).unwrap();
    let mut config = configuration(root).unwrap();
    config
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .prd_files
        .push("c.json".into());
    std::fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    owner.entries.push(super::super::Entry {
        path: "c.json".into(),
        fingerprint: format!("{:x}", Sha256::digest(&bytes)),
        task_ids: vec!["C".into()],
    });
    owner.continuity.parked.get_mut(&0).unwrap().tasks[0]
        .task_runtime
        .last_error = Some("Owner retained diagnostic before switching".into());
    let retained_runtime = owner.continuity.parked[&0].tasks[0].task_runtime.clone();
    store
        .apply_patch(
            &plan.id,
            &patch_with_deferred_check(&plan),
            &active,
            "Operator",
        )
        .unwrap();
    // The owner advances while the approved revision is still awaiting publication.
    super::super::continuity::switch(
        &paths,
        config.automation.coordinator.as_ref().unwrap(),
        &mut owner,
        active,
        2,
        false,
    )
    .unwrap();
    owner.status = "paused".into();
    owner.reason = Some("Pause at the new cursor".into());
    save(root, &owner).unwrap();
    let active_after_switch = dm::registry(root).unwrap();

    store.project_selected(root, Some(&plan.id)).unwrap();
    let saved = load(root).unwrap();
    assert_eq!(saved.next, 2);
    assert_eq!(saved.entries[2], owner.entries[2]);
    assert_eq!(saved.status, owner.status);
    assert_eq!(saved.reason, owner.reason);
    assert!(!saved.continuity.is_switching());
    assert_eq!(saved.entries[0].task_ids, vec!["T", "DEFERRED"]);
    assert_eq!(
        saved.entries[0].fingerprint,
        format!(
            "{:x}",
            Sha256::digest(std::fs::read(root.join("a.json")).unwrap())
        )
    );
    let retained = &saved.continuity.parked[&0];
    assert_eq!(retained.tasks[0].task_runtime, retained_runtime);
    assert_eq!(
        retained.tasks[0].title.as_deref(),
        Some("Reconciled retained contract")
    );
    assert_eq!(retained.find_task("DEFERRED").unwrap().state, "todo");
    assert_registry_unchanged(dm::registry(root).unwrap(), &active_after_switch);
}

#[test]
#[cfg(any(unix, windows))]
fn progress_lock_contention_preserves_state_and_outbox_then_allows_retry() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let mut owner = load(root).unwrap();
    owner.status = "paused".into();
    let revised = store
        .apply_patch(
            &plan.id,
            &patch_with_deferred_check(&plan),
            &active,
            "Operator",
        )
        .unwrap();
    let before = std::fs::read(super::super::state_path(root)).unwrap();
    let guard = super::super::progress_store::lock(root).unwrap();
    for error in [
        save(root, &owner).unwrap_err(),
        store.project_selected(root, Some(&plan.id)).unwrap_err(),
    ] {
        assert!(
            matches!(&error, crate::MaccError::Io { path, source, .. }
            if Path::new(path).ends_with("prd-queue-progress.lock") && source.kind() == std::io::ErrorKind::TimedOut),
            "Unexpected contention error: {error}"
        );
        assert!(error.to_string().contains("timed out"), "{error}");
    }
    assert_eq!(
        std::fs::read(super::super::state_path(root)).unwrap(),
        before
    );
    assert!(store.plan(&plan.id).unwrap().projected_version < revised.graph_version);
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
    drop(guard);

    store.project_selected(root, Some(&plan.id)).unwrap();
    save(root, &owner).unwrap();
    assert_eq!(
        store.plan(&plan.id).unwrap().projected_version,
        revised.graph_version
    );
    let saved = load(root).unwrap();
    assert_eq!(saved.status, "paused");
    assert_eq!(saved.entries[0].task_ids, vec!["T", "DEFERRED"]);
    assert_eq!(
        saved.continuity.parked[&0]
            .find_task("DEFERRED")
            .unwrap()
            .state,
        "todo"
    );
}

#[test]
fn owner_save_between_accepted_source_write_and_projection_rebinds_wake() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let config = configuration(root).unwrap();
    let cfg = config.automation.coordinator.as_ref().unwrap();
    let mut owner = load(root).unwrap();
    super::super::continuity::switch(
        &paths,
        cfg,
        &mut owner,
        dm::registry(root).unwrap(),
        0,
        false,
    )
    .unwrap();
    let request = serde_json::from_value(json!({
        "idempotency_key":"wake-during-publication", "task_id":"T", "kind":"decision", "risk":"high",
        "question":"Continue when the prerequisite is available?", "investigated":["Prerequisite unavailable"],
        "recommendation":"Wait for confirmation", "recommended_option_id":"confirm",
        "options":[{"id":"confirm","label":"Confirm availability"}]
    })).unwrap();
    let decision = store
        .submit(
            &plan,
            request,
            "agent:T",
            "agent",
            &dm::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(decision.status, "pending_human");
    let mut active = dm::registry(root).unwrap();
    active.tasks[0]
        .task_runtime
        .extra
        .insert("decision_wait".into(), json!(decision.id));
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &active.to_value().unwrap(),
    )
    .unwrap();
    assert!(!super::super::recovery::arm_blocked_run(
        &paths,
        cfg,
        &owner.entries[0],
        &mut Default::default()
    )
    .unwrap());
    let wake_path = root.join(".macc/state/resume-after-decision.json");
    let original_wake: Value = serde_json::from_slice(&std::fs::read(&wake_path).unwrap()).unwrap();
    let revised = store
        .apply_patch(
            &plan.id,
            &patch_with_deferred_check(&plan),
            &active,
            "Operator",
        )
        .unwrap();
    // Deterministic crash boundary: the native commit is durable and its accepted
    // bytes are written, but the queue hook and outbox ACK have not happened yet.
    std::fs::write(
        root.join("a.json"),
        serde_json::to_vec_pretty(&revised.graph).unwrap(),
    )
    .unwrap();
    save(root, &owner).unwrap();
    let saved = load(root).unwrap();
    let rebound: Value = serde_json::from_slice(&std::fs::read(&wake_path).unwrap()).unwrap();
    assert_ne!(rebound["entry"], original_wake["entry"]);
    assert_eq!(
        rebound["entry"],
        serde_json::to_value(&saved.entries[0]).unwrap()
    );
    assert_eq!(rebound["decisions"], original_wake["decisions"]);
    assert_eq!(
        rebound["operator_requested"],
        original_wake["operator_requested"]
    );
    assert_eq!(rebound["projection"]["plan_id"], plan.id);
    assert_eq!(
        rebound["projection"]["graph_version"],
        revised.graph_version
    );
    assert_eq!(
        rebound["projection"]["source_digest"],
        revised.source_digest
    );
    assert!(store.plan(&plan.id).unwrap().projected_version < revised.graph_version);

    store.project_selected(root, Some(&plan.id)).unwrap();
    let after_ack: Value = serde_json::from_slice(&std::fs::read(&wake_path).unwrap()).unwrap();
    assert_eq!(
        after_ack, rebound,
        "native replay must not lose or replace the rebound wake"
    );
    assert_eq!(
        store.plan(&plan.id).unwrap().projected_version,
        revised.graph_version
    );
    assert_eq!(load(root).unwrap().entries[0], saved.entries[0]);
}
