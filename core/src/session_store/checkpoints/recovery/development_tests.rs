#![cfg(test)]
use super::*;
use crate::coordinator::{
    control_plane::advance_tasks_native, decisions as dm, engine, review_budget,
    runtime::CoordinatorRunState, types::CoordinatorEnvConfig,
};

#[tokio::test]
async fn development_commit_then_interrupted_review_at_one_slot() {
    replay(false).await;
}

#[tokio::test]
async fn restart_completes_the_same_validated_review_without_a_new_invocation() {
    replay(true).await;
}

async fn replay(completed: bool) {
    let (tmp, id, _) = setup_with_prd(|graph| {
        graph["tasks"][1]["id"] = json!("VERIFY");
        graph["tasks"][1]["dependencies"] = json!(["A"]);
    });
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-01");
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    let cfg = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    let p = dm::Policy {
        enabled: true,
        ..Default::default()
    };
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
    let request = request_for(root, &worker);
    let prepared = prepare(root, &request).unwrap();
    let lease = super::super::super::tests::claim(root, &request, &prepared);
    if completed {
        std::fs::remove_file(worker.join("code.txt")).unwrap();
    } else {
        std::fs::write(worker.join("code.txt"), "retained fix").unwrap();
    }
    std::fs::write(worker.join("proof.txt"), "device evidence").unwrap();
    let old = finish(
        root,
        &FinishRequest {
            key: lease.key.clone(),
            phase: "dev".into(),
            result: "success".into(),
            acknowledged: true,
        },
    )
    .unwrap();
    release(root, &lease.key, true).unwrap();
    git(&worker, &["add", "code.txt", "proof.txt"]);
    git(
        &worker,
        &[
            "commit",
            "-qm",
            "feat: A\n\n[macc:task A]\n[macc:phase dev]",
        ],
    );
    let head = crate::git::head_commit(&worker).unwrap();
    let task = &mut snapshot.registry.tasks[0];
    task.state = "in_progress".into();
    task.ensure_worktree().last_commit = Some(old.source_revision.clone());
    task.task_runtime=serde_json::from_value(json!({"claim_id":"dev-claim","current_phase":"dev","completion_kind":"success_with_changes","status":"phase_done","run_id":"run-a","coordinator_epoch":4})).unwrap();
    task.task_runtime.extra.insert(
        "verified_handoff_owner".into(),
        json!({"claim":"dev-claim","revision":old.source_revision,"phase":"dev","checkpoint":id}),
    );
    storage.save_snapshot(&snapshot).unwrap();
    let task = &mut snapshot.registry.tasks[0];
    storage.append_event(&json!({"type":"commit_created","source":"coordinator-worktree:A","task_id":"A","run_id":"run-a","coordinator_epoch":4,"claim_id":"dev-claim","phase":"dev","status":"done","payload":{"sha":head}})).unwrap();
    std::fs::write(worker.join("extra"), "unknown").unwrap();
    assert!(development::publish(root, task).is_err());
    std::fs::remove_file(worker.join("extra")).unwrap();
    development::publish(root, task).unwrap();
    assert_eq!(task.last_commit(), Some(head.as_str()));
    assert_eq!(
        task.task_runtime.extra["verified_handoff_owner"]["revision"],
        head
    );
    let updated = task.task_runtime.extra[development::PUBLISHED]["checkpoint"]
        .as_str()
        .unwrap();
    assert_ne!(updated, old.id);
    assert_eq!(get(root, updated).unwrap().source_revision, head);
    // Crash between checkpoint publication and the registry save.
    let mut registry = storage.load_registry().unwrap();
    let task = &mut registry.tasks[0];
    development::publish(root, task).unwrap();
    assert_eq!(
        task.task_runtime.extra[development::PUBLISHED]["checkpoint"],
        updated
    );
    review_budget::reserve(task, Some(1), 2).unwrap();
    task.task_runtime
        .start_phase("review", "2026-12-31T02:22:40Z");
    let attempt = "review-1";
    let (context, _) = store
        .issue(&plan, "A", attempt, "review", &worker, &p)
        .unwrap();
    store
        .issued(&plan.id, attempt, "review", &context.render(), &p)
        .unwrap();
    task.task_runtime.extra.insert("decision_context".into(),json!({"attempt_id":attempt,"phase":"review","plan_id":plan.id,"digest":context.context_digest}));
    task.task_runtime.extra.insert(
        "review_refresh_required".into(),
        json!("independent review required"),
    );
    let binding = if completed {
        store
            .complete(
                &plan.id,
                attempt,
                "review",
                &format!(
                    "MACC_DECISION_ACK: {}\nMACC_DECISION_COMPLIANCE: {{}}\nREVIEW_VERDICT: OK\n",
                    context.context_digest
                ),
                &p,
            )
            .unwrap();
        json!({"started":1,"claim":"dev-claim","worker":worker,"branch":"worker-01","generation":task.task_runtime.heartbeat_source,"head":head})
    } else {
        task.state = "blocked".into();
        task.task_runtime.set_last_error_details(
            "DM_CONTEXT",
            "decisions",
            "Context completion was not accepted",
        );
        Value::Null
    };
    if !completed {
        registry.tasks.push(crate::coordinator::model::Task {
            id: "VERIFY".into(),
            state: "todo".into(),
            dependencies: vec!["A".into()],
            ..Default::default()
        });
        crate::coordinator::task_selector::reconcile_task_blocks(&mut registry, "now");
    }
    snapshot.registry = registry;
    snapshot.events = storage.load_snapshot().unwrap().events;
    storage.save_snapshot(&snapshot).unwrap();
    // A concurrent controller sync must not rebind the active review.
    let mut during = storage.load_registry().unwrap();
    let guard = crate::coordinator::control_plane::phase_owner::acquire(root, "A")
        .unwrap()
        .unwrap();
    let task = &mut during.tasks[0];
    task.state = "testing".into();
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("context_refresh"));
    let generation = task.task_runtime.heartbeat_source.clone();
    dm::sync(root, Path::new("prd.json"), &mut during).unwrap();
    assert_eq!(during.tasks[0].state, "testing");
    assert_eq!(during.tasks[0].task_runtime.heartbeat_source, generation);
    assert_eq!(
        during.tasks[0].task_runtime.extra["decision_wait"],
        "context_refresh"
    );
    drop(guard);
    assert!(!crate::coordinator::control_plane::phase_owner::busy(root, &during.tasks[0]).unwrap());
    for (kind, status, payload) in [
        ("phase_dispatched", "started", json!({"attempt_id":attempt})),
        (
            "phase_output_recorded",
            if completed { "validated" } else { "suspended" },
            json!({"message":json!({"attempt":attempt,"review":binding,"exit_code":if completed{0}else{143}}).to_string()}),
        ),
    ] {
        storage.append_event(&json!({"type":kind,"task_id":"A","source":"coordinator:native","run_id":"run-a","coordinator_epoch":4,"phase":"review","status":status,"payload":payload})).unwrap();
    }
    let env = CoordinatorEnvConfig {
        max_review_cycles: Some(1),
        disable_testing: Some(true),
        ..Default::default()
    };
    let mut driver = CoordinatorRunState::new();
    let review = phase_request(root, &worker, "review");
    let prepared = prepare(root, &review).unwrap();
    let reviewer = super::super::super::tests::claim(root, &review, &prepared);
    if completed {
        finish(
            root,
            &FinishRequest {
                key: reviewer.key.clone(),
                phase: "review".into(),
                result: "success".into(),
                acknowledged: true,
            },
        )
        .unwrap();
        release(root, &reviewer.key, true).unwrap();
        let mut current = storage.load_registry().unwrap();
        let task = &mut current.tasks[0];
        assert!(
            crate::coordinator::control_plane::phase_recovery::reconcile(
                root,
                task,
                Some(1),
                "now"
            )
        );
        assert_eq!(task.state, "pr_open", "{:?}", task.task_runtime);
        assert_eq!(task.task_runtime.review_cycles, Some(1));
        assert_eq!(
            store
                .review_receipt(&plan.id, attempt)
                .unwrap()
                .unwrap()
                .reviewed_commit,
            Some(head)
        );
        return;
    }
    advance_tasks_native(root, &env, None, None, 2, &mut driver, None)
        .await
        .unwrap();
    let waiting = storage.load_registry().unwrap();
    assert_eq!(waiting.tasks[0].task_runtime.reserved_review_attempts(), 1);
    assert!(waiting.tasks[0]
        .task_runtime
        .extra
        .contains_key("phase_recovery_wait"));
    let (db, _) = db::active(root).unwrap();
    db.execute(
        "UPDATE session_leases SET owner_process_id=99999999,expires_at=0",
        [],
    )
    .unwrap();
    for _ in 0..2 {
        advance_tasks_native(root, &env, None, None, 2, &mut driver, None)
            .await
            .unwrap();
        assert!(driver.phase_job.is_none());
        let registry = storage.load_registry().unwrap();
        let task = registry.find_task("A").unwrap();
        let dependent = &registry.find_task("VERIFY").unwrap().task_runtime;
        assert_eq!(dependent.last_error_code.as_deref(), Some("E905"));
        let detail = dependent.last_error_message.as_deref().unwrap();
        assert!(
            detail.contains("interrupted") && !detail.contains("DM_CONTEXT"),
            "{detail}"
        );
        assert_eq!(task.state, "blocked");
        assert_eq!(
            task.task_runtime.reserved_review_attempts(),
            0,
            "{:?}",
            task.task_runtime
        );
        assert_eq!(task.task_runtime.reviews_used(), 1);
        assert_eq!(
            task.task_runtime.extra["review_recovery"]["receipt"],
            "issued"
        );
        assert_eq!(
            task.task_runtime.extra["previous_phase_stop"]["code"],
            "DM_CONTEXT"
        );
        assert!(task
            .task_runtime
            .last_error_message
            .as_ref()
            .unwrap()
            .contains("interrupted"));
        assert!(engine::build_advance_actions(
            &registry.to_value().unwrap(),
            &Default::default(),
            "",
            Some(1),
            &Default::default(),
            true
        )
        .unwrap()
        .is_empty());
    }
}
