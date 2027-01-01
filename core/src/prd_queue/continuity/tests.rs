use super::*;
use serde_json::json;

fn staging_fixture(
    consultation: decisions::Consultation,
) -> (
    tempfile::TempDir,
    CoordinatorConfig,
    Progress,
    TaskRegistry,
    decisions::Store,
    decisions::Decision,
) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(std::process::Command::new("git")
        .args(["init", "-qb", "main"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    for (file, prd) in [
        (
            "a.json",
            json!({"tasks":[{"id":"A"},{"id":"CHILD","dependencies":["A"]},{"id":"DONE"}]}),
        ),
        ("b.json", json!({"tasks":[{"id":"B","dependencies":["A"]}]})),
        (
            "strict.json",
            json!({"requires_previous_prd_completion":true,"tasks":[{"id":"STRICT"}]}),
        ),
        (
            "mixed.json",
            json!({"tasks":[{"id":"C","dependencies":["B"]},{"id":"D","dependencies":["DONE"]}]}),
        ),
    ] {
        std::fs::write(root.join(file), prd.to_string()).unwrap();
    }
    let config = CoordinatorConfig {
        prd_files: ["a.json", "b.json", "strict.json", "mixed.json"]
            .map(str::to_owned)
            .to_vec(),
        reference_branch: Some("main".into()),
        decisions: Some(decisions::Policy {
            enabled: true,
            human_question_min_risk: consultation,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut canonical = crate::config::CanonicalConfig::default();
    canonical.automation.coordinator = Some(config.clone());
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    std::fs::write(root.join(".macc/macc.yaml"), canonical.to_yaml().unwrap()).unwrap();
    let progress = Progress {
        entries: validate(root, &config.prd_files).unwrap(),
        ..Default::default()
    };
    let original: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"A","state":"blocked","worktree":{"worktree_path":"/retained/worker","branch":"ai/worker"}},
        {"id":"CHILD","dependencies":["A"],"state":"todo"},
        {"id":"DONE","state":"merged"}
    ]})).unwrap();
    let mut store = decisions::Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("a.json"), "main", &original)
        .unwrap();
    let request: decisions::Request = serde_json::from_value(json!({
        "idempotency_key":"staging",
        "task_id":"A","kind":"intervention","question":"Provide staging?",
        "context":"No staging","recommendation":"Use staging",
        "investigated":["Checked host"],"risk":"high",
        "impact":{"evidence":["No staging configured"]},
        "intervention":{"action":"Connect staging","inaccessible_reason":"No access",
            "expected_result":"Endpoint available","verification":"Probe endpoint"},
        "options":[{"id":"unavailable","label":"Staging unavailable","intervention_response":"unable"}]
    })).unwrap();
    let policy = config.decisions.as_ref().unwrap();
    let request = store
        .submit(&plan, request, "agent:A", "agent", policy)
        .unwrap();
    (temp, config, progress, original, store, request)
}

#[test]
fn retained_tasks_are_never_delivery_credit_and_mixed_prds_can_progress() {
    let (temp, config, mut progress, mut original, mut store, request) =
        staging_fixture(decisions::Consultation::default());
    let root = temp.path();
    let policy = config.decisions.as_ref().unwrap();
    let response = decisions::AnswerInput {
        text: "Staging unavailable".into(),
        option: Some("unavailable".into()),
        outcome: decisions::AnswerOutcome::Reject,
        ..Default::default()
    };
    let rejected = store
        .answer_details(&request.id, request.version, &response, "Operator", policy)
        .unwrap();
    original.tasks[0]
        .task_runtime
        .extra
        .insert("decision_wait".into(), rejected.id.into());
    assert!(parkable(root, &progress, &original).unwrap());
    assert_eq!(next_ready(root, &progress, &original).unwrap(), Some(3));
    progress.next = 1;
    progress.continuity.parked.insert(0, original.clone());
    progress.continuity.floor = Some(0);
    let registry: TaskRegistry = serde_json::from_value(
        json!({"tasks":[{"id":"B","state":"todo","dependencies":["A"]}],
            "external_merged_task_ids":["A"]
        }),
    )
    .unwrap();
    assert!(parkable(root, &progress, &registry).unwrap());
    assert_eq!(next_ready(root, &progress, &registry).unwrap(), Some(3));

    switch(
        &ProjectPaths::from_root(root),
        &config,
        &mut progress,
        registry,
        3,
        true,
    )
    .unwrap();
    assert_eq!(
        retained_tasks(root)
            .unwrap()
            .iter()
            .find(|t| t.id == "A")
            .unwrap()
            .worktree_path(),
        Some("/retained/worker")
    );
    let mut mixed: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"C","state":"todo","dependencies":["B"]},{"id":"D","state":"todo","dependencies":["DONE"]}
    ],"external_merged_task_ids":["A","B"]})).unwrap();
    sync_dependencies(root, &root.join("mixed.json"), &mut mixed).unwrap();
    assert_eq!(
        mixed.external_merged_task_ids,
        BTreeSet::from(["DONE".into()])
    );
    crate::coordinator::task_selector::reconcile_task_blocks(&mut mixed, "now");
    assert_eq!(mixed.find_task("C").unwrap().state, "blocked");
    assert_eq!(mixed.find_task("D").unwrap().state, "todo");

    // A crash after writing the cursor but before installing its registry
    // is recovered by the same path used at the next coordinator startup.
    progress.continuity.switching = true;
    progress.next = 0;
    save(root, &progress).unwrap();
    finish_switch(
        &ProjectPaths::from_root(root),
        &config,
        &mut load(root).unwrap(),
    )
    .unwrap();
    let restored = transition::registry(root, &config).unwrap();
    assert_eq!(restored.tasks, original.tasks);
    assert!(load(root).unwrap().continuity.parked.contains_key(&1));
    progress.next = 3;
    assert_eq!(record_delivery(&mut progress), 0);
    progress.next = 0;
    assert_eq!(record_delivery(&mut progress), 1);
    assert_eq!(progress.completed_count(), 2);
}

#[test]
fn shared_external_decision_continues_in_never_ask() {
    check_shared_wait(decisions::Consultation::NeverAsk, "blocked_external");
}

#[test]
fn pending_intervention_allows_other_prds_while_waiting_for_an_answer() {
    check_shared_wait(decisions::Consultation::High, "pending_human");
}

fn check_shared_wait(policy: decisions::Consultation, status: &str) {
    let (temp, config, mut progress, mut registry, store, decision) = staging_fixture(policy);
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    assert_eq!(decision.status, status);
    registry
        .extra
        .insert("decision_plan_id".into(), json!(decision.plan_id));
    let reason = "DM_PENDING: staging unavailable";
    registry.tasks[0]
        .task_runtime
        .set_last_error_details("E903", "precondition", reason);
    registry.tasks[0]
        .task_runtime
        .unmet_preconditions
        .push(reason.into());
    for id in ["A", "CHILD"] {
        let pending = decisions::pending_for_task(root, id).unwrap().unwrap();
        let task = registry.find_task_mut(id).unwrap();
        task.state = "blocked".into();
        pending.apply(&mut task.task_runtime);
    }
    assert_eq!(
        registry.tasks[0].task_runtime.last_error_origin.as_deref(),
        Some("precondition")
    );
    progress.status = "blocked".into();
    save(root, &progress).unwrap();
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    assert!(can_continue(root, &config).unwrap());
    assert_eq!(
        progress
            .next_after_wait(root, &config)
            .unwrap()
            .unwrap()
            .path,
        "mixed.json"
    );
    assert!(super::super::recovery::arm_blocked_run(
        &paths,
        &config,
        &progress.entries[0],
        &mut BTreeSet::new()
    )
    .unwrap());
    assert_eq!(
        crate::runtime::blocked::BlockedBreakdown::from_registry(&registry),
        crate::runtime::blocked::BlockedBreakdown {
            roots: 0,
            external_waits: 1,
            dependents: 1
        }
    );
    let target = continuation_target(root, &progress, &registry, &config)
        .unwrap()
        .unwrap();
    assert_eq!(target, 3);
    for (field, wrong) in [
        ("decision_wait_owner", "DONE"),
        ("last_error_origin", "precondition"),
        ("last_error_code", "E901"),
        ("last_error_message", "DM_COMPLIANCE: evidence missing"),
    ] {
        let mut bad = registry.to_value().unwrap();
        let child = bad["tasks"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|task| task["id"] == "CHILD")
            .unwrap();
        child["task_runtime"][field] = json!(wrong);
        let bad = TaskRegistry::from_value(&bad).unwrap();
        assert!(!parkable(root, &progress, &bad).unwrap(), "{field}");
        if field == "last_error_message" {
            let mut observed = bad.clone();
            let child = observed.find_task_mut("CHILD").unwrap();
            child.task_runtime.extra.remove("decision_wait");
            decisions::refresh_waits(root, &mut observed).unwrap();
            let runtime = &observed.find_task("CHILD").unwrap().task_runtime;
            assert_eq!(runtime.last_error_message.as_deref(), Some(wrong));
            assert!(!runtime.extra.contains_key("decision_wait"));
        }
        let mut parked = progress.clone();
        parked.continuity.parked.insert(0, bad);
        parked.next = target;
        assert!(
            ids(root, &parked, &TaskRegistry::default()).is_err(),
            "{field}"
        );
    }
    switch(
        &paths,
        &config,
        &mut progress,
        registry.clone(),
        target,
        true,
    )
    .unwrap();
    let restored = load(root).unwrap();
    assert_eq!(
        super::super::current(root, Some(&config)).label(),
        "mixed.json (4/4) · Still open: PRD 1"
    );
    let mut mixed = TaskRegistry::from_value(&json!({"tasks":[
        {"id":"C","state":"todo","dependencies":["B"]},
        {"id":"D","state":"todo","dependencies":["DONE"]}
    ]}))
    .unwrap();
    sync_dependencies(root, &root.join("mixed.json"), &mut mixed).unwrap();
    assert_eq!(
        mixed.external_merged_task_ids,
        BTreeSet::from(["DONE".into()])
    );
    crate::coordinator::task_selector::reconcile_task_blocks(&mut mixed, "now");
    assert_eq!(mixed.find_task("C").unwrap().state, "blocked");
    assert_eq!(mixed.find_task("D").unwrap().state, "todo");
    assert_eq!(restored.continuity.parked[&0], registry);
    assert_eq!(store.decision(&decision.id).unwrap().status, status);
    assert_eq!(
        decision_ready(root, &restored, &mixed, "main").unwrap(),
        None
    );
}

#[test]
fn suspended_decision_lends_execution_locks_and_reacquires_them_on_return() {
    use crate::coordinator::task_selector::{select_next_ready_task_typed, TaskSelectorConfig};

    let (temp, config, mut progress, mut original, _store, decision) =
        staging_fixture(decisions::Consultation::NeverAsk);
    let root = temp.path();
    let paths = ProjectPaths::from_root(root);
    let task = &mut original.tasks[0];
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!(decision.id));
    task.task_runtime
        .set_last_error_details("E903", "decisions", "External action required");
    task.exclusive_resources = vec![
        "integration".into(),
        "documentation".into(),
        "test-device-01".into(),
    ];
    assert!(parkable(root, &progress, &original).unwrap());
    switch(&paths, &config, &mut progress, original.clone(), 3, true).unwrap();

    // Reproduce a registry saved before the reservation policy changed.
    let mut mixed: TaskRegistry = serde_json::from_value(json!({
        "tasks":[
            {"id":"C","state":"todo","exclusive_resources":["test-device-01"]},
            {"id":"D","state":"todo","exclusive_resources":["integration","documentation"]}
        ],
        "queue_resource_reservations":{"integration":"A","documentation":"A","test-device-01":"A"}
    }))
    .unwrap();
    mixed.recompute_resource_locks("old");
    let selector = TaskSelectorConfig {
        default_tool: "worker".into(),
        enabled_tools: vec!["worker".into()],
        max_parallel: 1,
        ..Default::default()
    };
    assert!(select_next_ready_task_typed(&mixed, &selector).is_none());
    progress.status = "failed".into();
    progress.reason = Some("Coordinator made no progress for 5 cycles. D (exclusive resources held: integration, documentation)".into());
    save(root, &progress).unwrap();
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &mixed.to_value().unwrap(),
    )
    .unwrap();
    let preview = reporting::retained_resource_wait(root, &config)
        .unwrap()
        .unwrap();
    assert_eq!(preview.released_tasks, ["D"]);
    assert!(preview.owners.iter().any(|owner| owner.contains("task A")));
    assert_eq!(
        transition::registry(root, &config)
            .unwrap()
            .resource_locks
            .len(),
        3
    );
    sync_dependencies(root, &root.join("mixed.json"), &mut mixed).unwrap();
    mixed.recompute_resource_locks("new");
    assert_eq!(mixed.resource_locks.len(), 1);
    assert_eq!(
        mixed.resource_locks["test-device-01"].task_id,
        "retained-prd:A"
    );
    assert_eq!(
        select_next_ready_task_typed(&mixed, &selector).unwrap().id,
        "D"
    );
    assert_eq!(
        retained_tasks(root)
            .unwrap()
            .into_iter()
            .find(|t| t.id == "A")
            .unwrap(),
        original.tasks[0]
    );
    mixed.tasks[1].state = "merged".into();
    assert!(parkable(root, &progress, &mixed).unwrap());
    switch(&paths, &config, &mut progress, mixed, 0, true).unwrap();
    let mut restored = transition::registry(root, &config).unwrap();
    assert!(restored.resource_locks.is_empty());
    assert_eq!(restored.tasks[0], original.tasks[0]);
    restored.tasks[0].state = "changes_requested".into();
    restored.recompute_resource_locks("resumed");
    for name in &original.tasks[0].exclusive_resources {
        assert_eq!(restored.resource_locks[name].task_id, "A");
    }
}

fn retained_retries() -> TaskRegistry {
    TaskRegistry::from_value(&json!({"tasks":[
        {"id":"A","state":"todo","exclusive_resources":["shared","device"],
         "worktree":{"worktree_path":"/retained/one","branch":"worker-01"},
         "task_runtime":{"status":"failed","completion_kind":"error_with_changes","retries":1}},
        {"id":"CHILD","state":"blocked","exclusive_resources":["shared","device"],
         "worktree":{"worktree_path":"/retained/two","branch":"worker-02"},
         "task_runtime":{"status":"failed","last_error_code":"E902","completion_kind":"error_with_changes","retries":1}},
        {"id":"DONE","state":"merged"}
    ]})).unwrap()
}

#[test]
fn retained_retries_do_not_conflict_at_startup_or_reset_exhausted_work() {
    let (temp, config, mut progress, _, _store, _) =
        staging_fixture(decisions::Consultation::NeverAsk);
    let root = temp.path();
    let mut registry = retained_retries();
    progress.status = "blocked".into();
    progress.reason =
        Some("Coordinator cannot continue: the run finished with blocked tasks (3)".into());
    save(root, &progress).unwrap();
    let preview = |registry: &TaskRegistry| {
        crate::coordinator::state::coordinator_state_registry_save(
            root,
            &Default::default(),
            &registry.to_value().unwrap(),
        )
        .unwrap();
        reporting::retained_resource_wait(root, &config)
            .unwrap()
            .unwrap()
    };
    assert!(!parkable(root, &progress, &registry).unwrap());
    assert!(resources::reserved(root, &progress, &registry, None)
        .unwrap()
        .is_empty());
    assert_eq!(preview(&registry).released_tasks, ["A"]);
    let saved = transition::registry(root, &config).unwrap();
    assert_eq!(saved.tasks[1], registry.tasks[1]);
    registry.tasks[1].task_runtime.pid = Some(std::process::id().into());
    let wait = preview(&registry);
    assert!(wait.released_tasks.is_empty());
    assert!(wait
        .owners
        .iter()
        .any(|o| o.contains("shared") && o.contains("CHILD") && reporting::is_resource_wait(o)));
    registry.tasks[1].task_runtime.pid = None;
    assert_eq!(preview(&registry).released_tasks, ["A"]);
    registry.tasks[0].dependencies.push("CHILD".into());
    registry.external_merged_task_ids.insert("CHILD".into());
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    // A prior PRD cannot grant delivery credit to an unfinished local task.
    assert!(reporting::retained_resource_wait(root, &config)
        .unwrap()
        .is_none());
}

#[test]
fn retained_retries_reacquire_shared_resources_one_at_a_time() {
    use crate::coordinator::task_selector::{select_next_ready_task_typed, TaskSelectorConfig};
    let mut registry = retained_retries();
    registry.tasks[1].state = "todo".into();
    let selector = TaskSelectorConfig {
        default_tool: "worker".into(),
        enabled_tools: vec!["worker".into()],
        max_parallel: 2,
        max_same_worktree_retries: 1,
        ..Default::default()
    };
    let next = |r: &TaskRegistry| select_next_ready_task_typed(r, &selector);
    let first = next(&registry).unwrap();
    assert_eq!(first.id, "A");
    assert_eq!(first.resume_worktree.unwrap().path, "/retained/one");
    registry.tasks[0].state = "claimed".into();
    registry.recompute_resource_locks("claim");
    assert!(next(&registry).is_none());
    registry.tasks[0].state = "merged".into();
    registry.recompute_resource_locks("release");
    let second = next(&registry).unwrap();
    assert_eq!(second.id, "CHILD");
    assert_eq!(second.resume_worktree.unwrap().path, "/retained/two");
}

#[test]
fn stopped_fix_wait_rechecks_the_reused_worker_without_requeuing_or_buying_a_review() {
    let (temp, mut config, mut progress, _, _store, _) =
        staging_fixture(decisions::Consultation::NeverAsk);
    let root = temp.path();
    config.max_review_cycles = Some(2);
    progress.status = "failed".into();
    progress.reason=Some("Validation error: MACC-PRD-RESOURCE-WAIT task A awaits code held by DONE on /worker-02 (session lease still active)".into());
    save(root, &progress).unwrap();
    let mut registry=TaskRegistry::from_value(&json!({"tasks":[
        {"id":"A","state":"changes_requested","exclusive_resources":["code","device"],
         "worktree":{"worktree_path":"/worker-01","branch":"fix"},
         "task_runtime":{"claim_id":"verify","status":"idle","current_phase":"fix","review_cycles":2}},
        {"id":"CHILD","state":"claimed","exclusive_resources":["docs"],
         "worktree":{"worktree_path":"/worker-02","branch":"spec"},
         "task_runtime":{"claim_id":"spec","status":"running","current_phase":"dev","pid":std::process::id()}},
        {"id":"DONE","state":"merged","exclusive_resources":["code"],"worktree":{"worktree_path":"/worker-02","branch":"old"}}
    ]})).unwrap();
    registry.recompute_resource_locks("now");
    let persist = |registry: &TaskRegistry| {
        crate::coordinator::state::coordinator_state_registry_save(
            root,
            &Default::default(),
            &registry.to_value().unwrap(),
        )
        .unwrap();
    };
    persist(&registry);
    let wait = reporting::retained_resource_wait(root, &config)
        .unwrap()
        .unwrap();
    assert!(wait.released_tasks.is_empty());
    assert!(wait.owners.iter().any(|o| o.contains("CHILD")));
    registry.tasks[1].task_runtime.pid = Some(2_000_000_000);
    persist(&registry);
    let wait = reporting::retained_resource_wait(root, &config)
        .unwrap()
        .unwrap();
    assert_eq!(wait.released_tasks, ["A"]);
    let saved = transition::registry(root, &config).unwrap();
    assert_eq!(saved.tasks[0], registry.tasks[0]);
    config.max_review_cycles = Some(1);
    assert!(reporting::retained_resource_wait(root, &config)
        .unwrap()
        .is_none());
}
