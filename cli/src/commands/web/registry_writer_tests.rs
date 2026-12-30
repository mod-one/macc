use super::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use macc_core::coordinator_storage::{operator, TransitionMutation};
use serde_json::{json, Value};
use tower::ServiceExt;

fn fixture() -> (tempfile::TempDir, Router, SqliteStorage) {
    let dir = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(dir.path());
    let store = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let blocked = |id| {
        let mut task = registry_task(id, id, "blocked", Some("tool-a"));
        task.task_runtime.set_status(RuntimeStatus::Failed);
        task.task_runtime.last_error_code = Some("E101".into());
        task
    };
    let mut child = registry_task("C", "Child", "todo", None);
    child.dependencies = vec!["A".into()];
    let mut worker = registry_task("D", "Worker", "in_progress", Some("tool-a"));
    worker.exclusive_resources = vec!["device".into()];
    worker.task_runtime.claim_id = Some("worker-1".into());
    let mut registry = TaskRegistry {
        tasks: vec![blocked("A"), blocked("B"), child, worker],
        ..Default::default()
    };
    let now = "2026-12-29T10:00:00Z";
    registry.recompute_resource_locks(now);
    macc_core::coordinator::task_selector::reconcile_task_blocks(&mut registry, now);
    assert_eq!(
        registry
            .find_task("C")
            .unwrap()
            .task_runtime
            .last_error_code
            .as_deref(),
        Some("E905")
    );
    store
        .save_snapshot(&CoordinatorSnapshot {
            registry,
            events: vec![registry_event("A", "seed", "task_dispatched")],
            cursor: None,
        })
        .unwrap();
    let state = test_web_state(
        dir.path(),
        Arc::new(TestEngine::with_fixtures()),
        WebAssetsMode::Embedded,
    );
    (dir, build_web_router(state), store)
}

pub(super) async fn post(app: Router, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/registry/tasks/{path}"))
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn concurrent_requeues_persist_both_successes_and_refresh_dependents() {
    let (_dir, app, store) = fixture();
    let before = store.load_snapshot().unwrap();
    let conn = store.open().unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (a, b, ()) = tokio::join!(
        post(app.clone(), "A/requeue", json!({"kind":"requeue"})),
        post(app, "B/requeue", json!({"kind":"requeue"})),
        async {
            tokio::time::sleep(Duration::from_millis(650)).await;
            conn.execute_batch("ROLLBACK").unwrap();
        }
    );
    for (status, body) in [a, b] {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "todo");
    }
    let after = store.load_snapshot().unwrap();
    for id in ["A", "B", "C"] {
        let task = after.registry.find_task(id).unwrap();
        assert_eq!(task.state, "todo", "{id}");
        assert!(task.task_runtime.last_error_code.is_none());
    }
    assert_eq!(
        before.registry.find_task("D"),
        after.registry.find_task("D")
    );
    assert_eq!(
        before.registry.resource_locks["device"].claim_id,
        "worker-1"
    );
    assert_eq!(
        before.registry.resource_locks,
        after.registry.resource_locks
    );
    assert_eq!(after.events.len(), 1);
    assert_eq!(after.events[0].event_id, "seed");
}

#[tokio::test]
async fn simultaneous_edits_of_one_revision_return_one_conflict() {
    let (_dir, app, store) = fixture();
    let before = store.load_snapshot().unwrap();
    let revision = operator::revision(before.registry.find_task("A").unwrap()).unwrap();
    let edit = |tool: &str| json!({"kind":"reassign","tool":tool,"expectedRevision":revision});
    let (a, b) = tokio::join!(
        post(app.clone(), "A/reassign", edit("tool-b")),
        post(app.clone(), "A/reassign", edit("tool-c"))
    );
    let (won, lost) = if a.0 == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(won.0, StatusCode::OK, "{}", won.1);
    assert_eq!(lost.0, StatusCode::CONFLICT, "{}", lost.1);
    assert_ne!(won.1["revision"], revision);
    let stale = post(app, "A/abandon", json!({"expectedRevision":revision})).await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    let after = store.load_snapshot().unwrap();
    assert_eq!(
        operator::revision(after.registry.find_task("A").unwrap()).unwrap(),
        won.1["revision"]
    );
}

#[tokio::test]
async fn coordinator_transition_and_registry_action_do_not_replace_each_other() {
    let (_dir, app, store) = fixture();
    let paths = CoordinatorStoragePaths::from_project_paths(&ProjectPaths::from_root(_dir.path()));
    let conn = store.open().unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let writer = tokio::task::spawn_blocking(move || {
        SqliteStorage::new(paths)
            .apply_transition(&TransitionMutation {
                task_id: "B".into(),
                new_state: "testing".into(),
                pr_url: String::new(),
                reviewer: String::new(),
                reason: String::new(),
                now: "2026-12-29T10:01:00Z".into(),
            })
            .unwrap();
    });
    let (a, (), result) = tokio::join!(
        post(app, "A/requeue", json!({"kind":"requeue"})),
        async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            conn.execute_batch("ROLLBACK").unwrap();
        },
        writer
    );
    result.unwrap();
    assert_eq!(a.0, StatusCode::OK, "{}", a.1);
    let after = store.load_snapshot().unwrap();
    assert_eq!(after.registry.find_task("A").unwrap().state, "todo");
    assert_eq!(after.registry.find_task("B").unwrap().state, "testing");
    assert_eq!(after.registry.resource_locks["device"].task_id, "D");
}

#[tokio::test]
async fn stale_coordinator_snapshot_cannot_undo_an_acknowledged_edit() {
    let (_dir, app, store) = fixture();
    let mut stale = store.load_snapshot().unwrap();
    stale.registry.find_task_mut("B").unwrap().state = "testing".into();
    let reply = post(app, "A/retry", json!({})).await;
    assert_eq!(reply.0, StatusCode::OK, "{}", reply.1);
    assert!(matches!(
        store.save_snapshot(&stale),
        Err(MaccError::Coordinator {
            code: operator::STALE,
            ..
        })
    ));
    let mut fresh = store.load_snapshot().unwrap();
    assert_eq!(fresh.registry.find_task("A").unwrap().state, "todo");
    assert_eq!(fresh.registry.find_task("B").unwrap().state, "blocked");
    fresh.registry.find_task_mut("B").unwrap().state = "testing".into();
    store.save_snapshot(&fresh).unwrap();
    let after = store.load_snapshot().unwrap();
    assert_eq!(after.registry.find_task("A").unwrap().state, "todo");
    assert_eq!(after.registry.find_task("B").unwrap().state, "testing");
}

#[tokio::test]
async fn configured_json_writer_serializes_edits_and_rejects_stale_publication() {
    use macc_core::coordinator_storage::JsonStorage;
    let (dir, app, sqlite) = fixture();
    let paths = ProjectPaths::from_root(dir.path());
    let mut config = CanonicalConfig::default();
    let coordinator = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    coordinator.storage_mode = Some("json".into());
    coordinator.task_registry_file = Some("custom.json".into());
    fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    let mut storage = CoordinatorStoragePaths::from_project_paths(&paths);
    storage.registry_json_path = dir.path().join("custom.json");
    let store = JsonStorage::new(storage);
    let stale = sqlite.load_snapshot().unwrap();
    store.save_snapshot(&stale).unwrap();
    let (a, b) = tokio::join!(
        post(app.clone(), "A/requeue", json!({"kind":"requeue"})),
        post(app, "B/requeue", json!({"kind":"requeue"}))
    );
    for (status, body) in [a, b] {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert!(matches!(
        store.save_snapshot(&stale),
        Err(MaccError::Coordinator {
            code: operator::STALE,
            ..
        })
    ));
    let after = store.load_snapshot().unwrap();
    for id in ["A", "B"] {
        assert_eq!(after.registry.find_task(id).unwrap().state, "todo");
        assert_eq!(
            sqlite
                .load_snapshot()
                .unwrap()
                .registry
                .find_task(id)
                .unwrap()
                .state,
            "blocked"
        );
    }
}

#[tokio::test]
async fn phase_actions_revalidate_the_assignment_and_resource_owner() {
    let (dir, app, store) = fixture();
    let mut snapshot = store.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.exclusive_resources = vec!["device".into()];
    task.state = "in_progress".into();
    task.task_runtime.set_status(RuntimeStatus::PhaseDone);
    task.task_runtime.current_phase = Some("dev".into());
    task.task_runtime.last_error_code = None;
    task.task_runtime.claim_id = Some("original".into());
    task.worktree = Some(TaskWorktree {
        worktree_path: Some(dir.path().display().to_string()),
        branch: Some("candidate".into()),
        ..Default::default()
    });
    store.save_snapshot(&snapshot).unwrap();
    let get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/registry/tasks/A")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let viewed: Value =
        serde_json::from_slice(&get.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let revision = viewed["revision"].as_str().unwrap();
    let body = json!({"expectedRevision":revision});
    let locked = post(app.clone(), "A/run-testing", body.clone()).await;
    assert_eq!(locked.0, StatusCode::CONFLICT, "{}", locked.1);
    let mut snapshot = store.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.task_runtime.claim_id = Some("new-assignment".into());
    task.exclusive_resources = vec!["other".into()];
    store.save_snapshot(&snapshot).unwrap();
    for path in ["A/retry", "A/run-testing", "A/run-review"] {
        let response = post(app.clone(), path, body.clone()).await;
        assert_eq!(response.0, StatusCode::CONFLICT, "{path} {}", response.1);
    }
    let requested = post(app, "A/run-testing", json!({})).await;
    assert_eq!(requested.0, StatusCode::OK, "{}", requested.1);
    assert_eq!(requested.1["state"], "in_progress");
    let after = store.load_snapshot().unwrap();
    assert_eq!(after.registry.resource_locks["device"].task_id, "D");
    assert_eq!(
        after.registry.resource_locks["other"].claim_id,
        "new-assignment"
    );
}
