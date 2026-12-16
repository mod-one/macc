use super::*;
use crate::coordinator::{
    model::ExternalBlockResolution,
    task_selector::{reconcile_task_blocks, select_next_ready_task_typed, TaskSelectorConfig},
};
use serde_json::json;

fn fixture() -> (tempfile::TempDir, CoordinatorConfig, Progress, TaskRegistry) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(std::process::Command::new("git")
        .args(["init", "-qb", "main"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    let block = json!({"reason":"Supported desktop unavailable", "clears_when":"Windows 24H2 interactive desktop available", "tracking_id":"WINDOWS-LAB"});
    let first = json!({"tasks":[
        {"id":"ROOT", "category":"verification", "acceptance_criteria":["Run Windows checks"], "blocked_on_external":block, "exclusive_resources":["windows-lab"]},
        {"id":"CHILD", "dependencies":["ROOT"]}, {"id":"DONE"}
    ]});
    for (name, prd) in [
        ("a.json", first),
        (
            "b.json",
            json!({"tasks":[{"id":"DEP", "dependencies":["CHILD"]}]}),
        ),
        (
            "strict.json",
            json!({"requires_previous_prd_completion":true,"tasks":[{"id":"STRICT"}]}),
        ),
        (
            "mixed.json",
            json!({"tasks":[{"id":"BUSY", "exclusive_resources":["windows-lab"]}, {"id":"FREE", "dependencies":["DONE"]}]}),
        ),
    ] {
        std::fs::write(root.join(name), prd.to_string()).unwrap();
    }
    let cfg = CoordinatorConfig {
        prd_files: ["a.json", "b.json", "strict.json", "mixed.json"]
            .map(str::to_owned)
            .to_vec(),
        reference_branch: Some("main".into()),
        ..Default::default()
    };
    let mut canonical = crate::config::CanonicalConfig::default();
    canonical.automation.coordinator = Some(cfg.clone());
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    std::fs::write(root.join(".macc/macc.yaml"), canonical.to_yaml().unwrap()).unwrap();
    let progress = Progress {
        entries: validate(root, &cfg.prd_files).unwrap(),
        ..Default::default()
    };
    let mut registry: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"ROOT", "state":"todo", "blocked_on_external":block, "exclusive_resources":["windows-lab"],
          "worktree":{"worktree_path":"/retained/worker", "branch":"ai/retained"}},
        {"id":"CHILD", "state":"todo", "dependencies":["ROOT"]},
        {"id":"DONE", "state":"merged"}
    ]})).unwrap();
    reconcile_task_blocks(&mut registry, "2026-12-03T00:00:00Z");
    (tmp, cfg, progress, registry)
}

#[test]
fn external_wait_continues_independent_prds_without_credit_or_worker_resource_reuse() {
    let (tmp, cfg, mut progress, registry) = fixture();
    let root = tmp.path();
    assert_eq!(
        registry.tasks[0].task_runtime.last_error_code.as_deref(),
        Some("E904")
    );
    assert_eq!(
        registry.tasks[1].task_runtime.last_error_code.as_deref(),
        Some("E905")
    );
    assert!(parkable(root, &progress, &registry).unwrap());
    assert_eq!(next_ready(root, &progress, &registry).unwrap(), Some(3));
    let paths = ProjectPaths::from_root(root);
    switch(&paths, &cfg, &mut progress, registry.clone(), 3, true).unwrap();
    let restored_progress = load(root).unwrap();
    assert_eq!(restored_progress.continuity.parked[&0], registry);
    assert_eq!(
        retained_tasks(root).unwrap()[0].worktree_path(),
        Some("/retained/worker")
    );
    let mut mixed: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"BUSY", "state":"todo", "exclusive_resources":["windows-lab"]},
        {"id":"FREE", "state":"todo", "dependencies":["DONE"]}
    ], "external_merged_task_ids":["ROOT","CHILD","DONE"]}))
    .unwrap();
    sync_dependencies(root, &root.join("mixed.json"), &mut mixed).unwrap();
    assert_eq!(
        mixed.external_merged_task_ids,
        BTreeSet::from(["DONE".into()])
    );
    mixed.recompute_resource_locks("now");
    assert_eq!(
        mixed.resource_locks["windows-lab"].task_id,
        "retained-prd:ROOT"
    );
    mixed.resource_locks.clear();
    mixed.recompute_resource_locks("now");
    let selector = TaskSelectorConfig {
        enabled_tools: vec!["codex".into()],
        default_tool: "codex".into(),
        max_parallel: 1,
        external_merged_ids: mixed.external_merged_task_ids.iter().cloned().collect(),
        ..Default::default()
    };
    assert_eq!(
        select_next_ready_task_typed(&mixed, &selector).unwrap().id,
        "FREE"
    );
    mixed.tasks[1].state = "merged".into();
    assert!(select_next_ready_task_typed(&mixed, &selector).is_none());
    assert!(parkable(root, &progress, &mixed).unwrap());
    std::fs::write(
        root.join("last.json"),
        json!({"tasks":[
            {"id":"NEXT","exclusive_resources":["documentation"]}
        ]})
        .to_string(),
    )
    .unwrap();
    progress
        .entries
        .push(validate(root, &["last.json".into()]).unwrap().remove(0));
    assert_eq!(next_ready(root, &progress, &mixed).unwrap(), Some(4));
    assert!(!registry.tasks[0].satisfies_dependants());
    assert_eq!(progress.completed_count(), 0);
}

#[test]
fn cleared_condition_enables_verification_not_delivery_and_rejects_stale_clearance() {
    let (tmp, cfg, mut progress, registry) = fixture();
    progress.continuity.floor = Some(0);
    progress.continuity.parked.insert(0, registry);
    progress.next = 3;
    let current = TaskRegistry::default();
    assert_eq!(
        continuation_target(tmp.path(), &progress, &current, &cfg).unwrap(),
        None
    );
    let task = &mut progress.continuity.parked.get_mut(&0).unwrap().tasks[0];
    let block = task.blocked_on_external.as_ref().unwrap();
    task.task_runtime.external_block_resolution = Some(ExternalBlockResolution {
        evidence: "Observed Windows 24H2 interactive desktop".into(),
        resolved_at: "2026-12-03T00:00:00Z".into(),
        block_reason: block.reason.clone(),
        tracking_id: block.tracking_id.clone(),
        block_digest: Some(decisions::digest(block)),
    });
    assert!(task.external_block_is_cleared());
    assert!(!task.satisfies_dependants());
    assert_eq!(
        continuation_target(tmp.path(), &progress, &current, &cfg).unwrap(),
        Some(0)
    );
    progress.continuity.parked.get_mut(&0).unwrap().tasks[0]
        .task_runtime
        .external_block_resolution
        .as_mut()
        .unwrap()
        .block_digest = Some("stale".into());
    assert_eq!(
        continuation_target(tmp.path(), &progress, &current, &cfg).unwrap(),
        None
    );
}

#[test]
fn infrastructure_blocks_and_live_retained_workers_cannot_be_parked_as_external_waits() {
    let (tmp, _cfg, mut progress, registry) = fixture();
    for code in ["E903", "E414", "E901", "E101", "E902"] {
        let mut changed = registry.clone();
        changed.tasks[0].task_runtime.last_error_code = Some(code.into());
        assert!(
            !parkable(tmp.path(), &progress, &changed).unwrap(),
            "{code}"
        );
        progress.next = 3;
        progress.continuity.parked.insert(0, changed);
        assert!(next_ready(tmp.path(), &progress, &TaskRegistry::default()).is_err());
        progress.next = 0;
        progress.continuity.parked.clear();
    }
    let mut changed = registry;
    changed.tasks[0].task_runtime.pid = Some(i64::from(std::process::id()));
    assert!(!parkable(tmp.path(), &progress, &changed).unwrap());
    changed.tasks[0].task_runtime.pid = None;
    changed.tasks[0]
        .blocked_on_external
        .as_mut()
        .unwrap()
        .clears_when
        .clear();
    assert!(!parkable(tmp.path(), &progress, &changed).unwrap());
}

#[test]
fn pure_resource_conflicts_and_unresolved_conditions_are_not_independent_work() {
    let (tmp, _cfg, mut progress, registry) = fixture();
    let root = tmp.path();
    std::fs::write(
        root.join("mixed.json"),
        json!({"tasks":[{"id":"BUSY", "exclusive_resources":["windows-lab"]}]}).to_string(),
    )
    .unwrap();
    assert!(next_ready(root, &progress, &registry).is_err());
    progress.entries[3] = validate(root, &["mixed.json".into()]).unwrap().remove(0);
    assert_eq!(next_ready(root, &progress, &registry).unwrap(), None);
}

#[test]
fn explicit_reservations_only_apply_to_idle_verified_waits() {
    let (tmp, _, progress, mut registry) = fixture();
    let root = tmp.path();
    let task = &mut registry.tasks[0];
    task.exclusive_resources.push("dedicated-slot".into());
    task.retained_resources = Some(BTreeSet::from(["dedicated-slot".into()]));
    let locks = resources::reserved(root, &progress, &registry, None).unwrap();
    assert_eq!(
        locks,
        BTreeMap::from([("dedicated-slot".into(), "ROOT".into())])
    );
    registry.tasks[0].task_runtime.pid = Some(i64::from(std::process::id()));
    assert_eq!(
        resources::reserved(root, &progress, &registry, None)
            .unwrap()
            .len(),
        2
    );
    registry.tasks[0].task_runtime.pid = None;
    registry.tasks[0].task_runtime.last_error_code = Some("E901".into());
    assert_eq!(
        resources::reserved(root, &progress, &registry, None)
            .unwrap()
            .len(),
        2
    );
}
