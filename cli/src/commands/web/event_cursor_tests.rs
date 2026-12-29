use super::*;
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn fixture() -> (tempfile::TempDir, WebState, SqliteStorage) {
    let dir = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(dir.path());
    let store = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot
        .registry
        .tasks
        .push(registry_task("A", "Test", "todo", None));
    snapshot.events.push(dispatch());
    store.save_snapshot(&snapshot).unwrap();
    let state = test_web_state(
        dir.path(),
        Arc::new(WebTestEngine::with_event_snapshots(Vec::new())),
        WebAssetsMode::Embedded,
    );
    (dir, state, store)
}

fn dispatch() -> CoordinatorEventRecord {
    let mut record = registry_event("A", "dispatch", "task_dispatched");
    record.seq = 1798560070775005032;
    record
}

async fn frame(body: &mut Body) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
            let text = String::from_utf8(frame.to_vec()).unwrap();
            if !text.contains("ownership_changed") {
                return text;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn live_and_reconnected_streams_use_ingestion_order_for_both_scopes() {
    for endpoint in ["/api/v1/events", "/api/v1/tasks/A/stream"] {
        let (_dir, state, db) = fixture();
        let app = build_web_router(state);
        let connect = |id: &str| {
            app.clone().oneshot(
                Request::builder()
                    .uri(format!("{endpoint}?last_event_id=dispatch"))
                    .header("Last-Event-ID", id)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let mut body = connect("dispatch").await.unwrap().into_body();
        db.append_event_record(&registry_event("B", "other", "started"))
            .unwrap();
        db.append_event_record(&registry_event("A", "result", "phase_result"))
            .unwrap();
        if endpoint.ends_with("events") {
            assert!(frame(&mut body).await.contains("id: cursor-v2-2"));
        }
        let result = frame(&mut body).await;
        assert!(
            result.contains("id: cursor-v2-3")
                && result.contains("\"event_id\":\"result\"")
                && result.contains("\"seq\":1"),
            "{result}"
        );
        drop(body);
        db.append_event_record(&registry_event("A", "terminal", "failed"))
            .unwrap();
        let mut body = connect("cursor-v2-3").await.unwrap().into_body();
        let terminal = frame(&mut body).await;
        assert!(
            terminal.contains("id: cursor-v2-4") && terminal.contains("\"event_id\":\"terminal\""),
            "{terminal}"
        );
    }
}

#[tokio::test]
async fn delayed_subscriber_crosses_poll_limit_and_legacy_ids_replay_safely() {
    let (_dir, state, db) = fixture();
    let mut snapshot = CoordinatorSnapshot::empty();
    for i in 0..1002 {
        snapshot
            .events
            .push(registry_event("A", &format!("p-{i}"), "progress"));
    }
    db.save_snapshot(&snapshot).unwrap();
    let (page, cursor) = sse::initial_coordinator_events(&state, Some("dispatch".into()))
        .await
        .unwrap();
    assert_eq!((cursor, page.len()), (1, 1000));
    let last = page.back().unwrap().ingest_cursor().unwrap();
    let tail = sse::coordinator_events_after(&state, last).await.unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].event_id.as_deref(), Some("p-1000"));
    assert_eq!(tail[1].event_id.as_deref(), Some("p-1001"));
    for id in [
        "cursor-1798560070775005032",
        "hb-1-124",
        "evt-ownership_changed---1-123",
        "cursor-v2-99999",
    ] {
        let (page, cursor) = sse::initial_coordinator_events(&state, Some(id.into()))
            .await
            .unwrap();
        assert_eq!(cursor, 0);
        assert_eq!(page[0].event_id.as_deref(), Some("dispatch"));
    }
}
