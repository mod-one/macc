use super::*;
#[test]
fn coordinator_events_export_matches_v1() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let output = command(root, MACC)
        .args(["coordinator", "run", "--no-client", "--no-supervisor"])
        .output()
        .unwrap();
    fs::write(root.join(".macc/finish"), "").unwrap();
    assert!(output.status.success(), "{output:?}");
    acknowledged(root, &db);

    let path = root.join(".macc/log/coordinator/events.jsonl");
    let output = command(root, MACC)
        .args(["coordinator", "events-export"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let contents = fs::read_to_string(&path).unwrap();
    let events: Vec<serde_json::Value> = contents
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    let stored = db.load_snapshot().unwrap();
    assert_eq!(events.len(), stored.events.len());
    for (event, record) in events.iter().zip(&stored.events) {
        assert_eq!(*event, record.to_value().unwrap());
        record.validate_v1().unwrap();
    }
    assert!(events
        .iter()
        .any(|e| e["type"] == "phase_skipped" && e["phase"] == "test"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "process_registered" && e["phase"] == "ownership"));
    assert!(stored
        .events
        .iter()
        .any(|e| e.is_performer_runtime_event() && e.event_type == "phase_result"));
    if let Some(python) = std::env::var_os("MACC_EVENT_SCHEMA_PYTHON") {
        let status = Command::new(python)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../scripts/tests/coordinator_event_schema.py"
            ))
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    for kind in [
        "prd_queue_started",
        "prd_queue_stopped",
        "worktree_resumed",
        "coordinator_heartbeat",
        "process_registered",
        "phase_skipped",
        "started",
        "progress",
        "phase_result",
        "failed",
    ] {
        assert!(kinds.contains(&kind), "missing {kind} in {kinds:?}");
    }

    // An incompatible imported record must not silently disappear, pass as
    // v1, or overwrite the last successful export.
    let mut foreign = events[0].clone();
    foreign["event_id"] = "foreign".into();
    foreign["type"] = "undocumented_kind".into();
    assert!(db.append_event(&foreign).unwrap());
    let refused = command(root, MACC)
        .args(["coordinator", "events-export"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("undocumented_kind"),
        "{refused:?}"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), contents);
}
