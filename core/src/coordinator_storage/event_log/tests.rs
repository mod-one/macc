#![cfg(test)]
use super::*;
use crate::coordinator::loop_breaker::{LoopBreaker, THRESHOLD};

fn store(root: &std::path::Path) -> SqliteStorage {
    SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ))
}

fn event(id: &str, seq: i64, kind: &str) -> CoordinatorEventRecord {
    serde_json::from_value(json!({
        "event_id":id, "seq":seq, "task_id":"A", "type":kind, "run_id":"test",
        "source": if seq==1 {"performer:local"} else {"coordinator:native"},
        "severity":"error", "status":"failed", "msg":"Same error", "ingest_cursor":900000
    }))
    .unwrap()
}

#[test]
fn mixed_producers_page_and_resume_in_commit_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let seq = 1798560070775005032;
    db.append_event_record(&event("dispatch", seq, "task_dispatched"))
        .unwrap();
    let dispatch = db.latest_event_cursor().unwrap();
    let kinds = ["started", "progress", "progress", "phase_result", "failed"];
    for (i, kind) in kinds.iter().enumerate() {
        let record = event(&format!("p-{}", 5 - i), 1, kind);
        assert!(db.append_event_record(&record).unwrap());
        assert!(!db.append_event_record(&record).unwrap());
    }
    db.append_event_record(&event("native", seq + 1, "done"))
        .unwrap();
    let mut cursor = dispatch;
    let mut seen = Vec::new();
    for _ in 0..3 {
        let db = store(dir.path());
        let page = db.load_events_after(cursor, 2).unwrap();
        assert_eq!(page.len(), 2);
        for record in page {
            let next = record.ingest_cursor.unwrap();
            assert!(next > cursor);
            assert_eq!(db.event_cursor(&record.event_id).unwrap(), Some(next));
            assert_eq!(
                record.seq,
                if record.event_id == "native" {
                    seq + 1
                } else {
                    1
                }
            );
            cursor = next;
            seen.push(record.event_id);
        }
    }
    assert_eq!(seen, ["p-5", "p-4", "p-3", "p-2", "p-1", "native"]);
    assert!(db.load_events_after(cursor, 2).unwrap().is_empty());
    let snapshot = db.load_snapshot().unwrap();
    assert_eq!(snapshot.events[1].event_id, "p-5");
    db.save_snapshot(&snapshot).unwrap();
    assert_eq!(db.latest_event_cursor().unwrap(), cursor);
    assert_eq!(db.load_recent_events(2).unwrap()[0].event_type, "failed");
}

#[test]
fn v3_migration_preserves_replay_positions_and_never_reuses_deleted_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let conn = db.open().unwrap();
    conn.execute_batch("CREATE TABLE events (
            event_id TEXT PRIMARY KEY,seq INTEGER,ts TEXT,source TEXT,task_id TEXT,
            event_type TEXT,phase TEXT,status TEXT,payload_json TEXT NOT NULL,raw_json TEXT NOT NULL);
        PRAGMA user_version=3;").unwrap();
    for (row, id, seq) in [(7, "dispatch", 1000), (10, "result", 1)] {
        conn.execute(
            "INSERT INTO events(rowid,event_id,seq,payload_json,raw_json) VALUES(?1,?2,?3,'{}',?4)",
            params![
                row,
                id,
                seq,
                serde_json::to_string(&event(id, seq, "progress")).unwrap()
            ],
        )
        .unwrap();
    }
    db.init_schema(&conn).unwrap();
    assert_eq!(db.event_cursor("dispatch").unwrap(), Some(7));
    assert_eq!(
        db.load_events_after(7, 1).unwrap()[0].ingest_cursor,
        Some(10)
    );
    assert!(conn
        .execute("UPDATE events SET rowid=11 WHERE event_id='result'", [])
        .is_err());
    conn.execute_batch("DELETE FROM events WHERE rowid=10; VACUUM;")
        .unwrap();
    db.append_event_record(&event("new", 1, "phase_result"))
        .unwrap();
    assert!(db.latest_event_cursor().unwrap() > 10);
    assert_eq!(db.event_cursor("dispatch").unwrap(), Some(7));
}

#[test]
fn loop_breaker_sees_low_sequence_errors_once_across_page_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    db.append_event_record(&event("old", i64::MAX, "failed"))
        .unwrap();
    let mut breaker = LoopBreaker::default();
    breaker.start_after(db.latest_event_cursor().unwrap());
    for i in 0..=THRESHOLD {
        db.append_event_record(&event(&format!("worker-{i}"), 1, "failed"))
            .unwrap();
    }
    let first = db
        .load_events_after(breaker.cursor().unwrap(), THRESHOLD)
        .unwrap();
    assert_eq!(first.len(), THRESHOLD);
    assert!(breaker.observe(&first, 100).is_none());
    assert!(breaker.observe(&first, 100).is_none());
    let page = db.load_events_after(breaker.cursor().unwrap(), 1).unwrap();
    assert_eq!(breaker.observe(&page, 100).unwrap().count, THRESHOLD + 1);
}
