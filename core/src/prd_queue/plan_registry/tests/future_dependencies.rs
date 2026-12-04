use super::*;

#[test]
fn future_plan_patch_keeps_cross_prd_identities_without_completion_credit() {
    let (temp, mut store, _, _) = fixture();
    let root = temp.path();
    let before = dm::registry(root).unwrap();
    let graph = json!({"tasks":[{"id":"C","dependencies":["T"]}]});
    std::fs::write(root.join("c.json"), serde_json::to_vec(&graph).unwrap()).unwrap();
    let mut config = configuration(root).unwrap();
    config
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .prd_files
        .push("c.json".into());
    std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
    let mut known = TaskRegistry::default();
    known.extra.insert(
        "queue_blocked_dependencies".into(),
        json!(validation_dependencies(root).unwrap()),
    );
    let plan = store
        .ensure_plan(root, Path::new("c.json"), "main", &known)
        .unwrap();
    let selected = for_graph(root, &plan, &before).unwrap();
    assert!(selected.tasks.is_empty());
    assert!(selected.external_merged_task_ids.is_empty());
    assert!(selected.queue_blocked_dependencies().any(|id| id == "T"));
    let mut change = patch(&plan);
    change.operations = vec![Operation::UpdateTask {
        task_id: "C".into(),
        changes: BTreeMap::from([("notes".into(), json!("Retain verification"))]),
    }];
    let preview = store.preview_patch(&plan, &change, &before).unwrap();
    assert_eq!(preview["tasks"][0]["dependencies"], json!(["T"]));
    store
        .apply_patch(&plan.id, &change, &before, "Operator")
        .unwrap();
    assert_registry_unchanged(dm::registry(root).unwrap(), &before);
    assert_eq!(load(root).unwrap().next, 1);
    change.operations = vec![Operation::AddDependency {
        task_id: "C".into(),
        depends_on: "UNKNOWN".into(),
    }];
    let plan = store.plan(&plan.id).unwrap();
    change.base_graph_version = plan.graph_version;
    assert!(store
        .preview_patch(&plan, &change, &before)
        .unwrap_err()
        .to_string()
        .contains("Missing dependency"));
}
