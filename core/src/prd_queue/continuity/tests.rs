use super::*;
use serde_json::json;

#[test]
fn retained_tasks_are_never_delivery_credit_and_mixed_prds_can_progress() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(std::process::Command::new("git")
        .args(["init", "-qb", "main"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    for (file, prd) in [
        ("a.json", json!({"tasks":[{"id":"A"},{"id":"DONE"}]})),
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
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut canonical = crate::config::CanonicalConfig::default();
    canonical.automation.coordinator = Some(config.clone());
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    std::fs::write(root.join(".macc/macc.yaml"), canonical.to_yaml().unwrap()).unwrap();
    let mut progress = Progress {
        entries: validate(root, &config.prd_files).unwrap(),
        next: 1,
        ..Default::default()
    };
    let mut original: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"A","state":"blocked","worktree":{"worktree_path":"/retained/worker","branch":"ai/worker"}},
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
    progress.next = 0;
    assert!(parkable(root, &progress, &original).unwrap());
    assert_eq!(next_ready(root, &progress, &original, 1).unwrap(), Some(3));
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
    assert_eq!(next_ready(root, &progress, &registry, 2).unwrap(), Some(3));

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
