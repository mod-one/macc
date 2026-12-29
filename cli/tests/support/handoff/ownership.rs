use super::*;
use macc_core::coordinator::{control_plane::sync_registry_from_prd_native, model::Task};
use serde_json::{json, Value};

fn sync(root: &Path, db: &SqliteStorage) -> Task {
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let registry = db.load_snapshot().unwrap().registry;
    assert_eq!(registry.find_task("B").unwrap().state, "merged");
    registry.find_task("A").unwrap().clone()
}

fn refused(task: &Task, count: u64) {
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime.last_error_code.as_deref(), Some("E903"));
    assert_eq!(task.task_runtime.extra["context_refresh_attempts"], count);
}

#[test]
fn restored_ownership_reopens_only_the_retained_checkpoint() {
    for attempts in [2, 3] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = fixture::setup(root);
        let worker = root.join(".macc/worktree/worker-01");
        dm::check_applied_response_launch(root).unwrap();
        let inventory = worker.join(".macc/persistent/generated-project-files.json");
        let saved = fs::read(&inventory).unwrap();
        fs::remove_file(&inventory).unwrap();
        for i in 1..=attempts {
            refused(&sync(root, &db), i);
        }
        fs::write(&inventory, saved).unwrap();
        for check in [false, true] {
            if check {
                dm::check_applied_response_launch(root).unwrap();
            }
            let a = sync(root, &db);
            assert_eq!(a.state, "todo", "{:?}", a.task_runtime.last_error);
            assert_eq!(a.task_runtime.claim_id.as_deref(), Some("retained-dev"));
            assert!(!a
                .task_runtime
                .extra
                .contains_key("context_refresh_attempts"));
        }
        assert_eq!(
            git(&worker, &["rev-parse", "HEAD"]),
            git(root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            git(&worker, &["show", ":code.txt"]),
            "staged retained correction"
        );
        assert_eq!(
            fs::read_to_string(worker.join("code.txt")).unwrap(),
            "unfinished retained correction"
        );
        assert_eq!(
            fs::read_to_string(worker.join("capture-1935")).unwrap(),
            "evidence 1935"
        );
        assert!(!root.join(".macc/launches").exists());
    }
}

#[test]
fn incorrect_restoration_stays_fenced_and_unrelated_entries_do_not_reset_the_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    dm::check_applied_response_launch(root).unwrap();
    let inventory = worker.join(".macc/persistent/generated-project-files.json");
    let saved = fs::read(&inventory).unwrap();
    let contract = worker.join("worktree.prd.json");
    let before = fs::read(&contract).unwrap();
    let head = git(&worker, &["rev-parse", "HEAD"]);
    fs::remove_file(&inventory).unwrap();
    for i in 1..=3 {
        refused(&sync(root, &db), i);
    }
    let mut wrong: Value = serde_json::from_slice(&saved).unwrap();
    wrong["files"]["worktree.prd.json"] = json!("0".repeat(64));
    fs::write(&inventory, wrong.to_string()).unwrap();
    for i in 1..=3 {
        refused(&sync(root, &db), i);
    }
    let blocked = sync(root, &db);
    wrong["files"]["unrelated.txt"] = json!("1".repeat(64));
    fs::write(&inventory, wrong.to_string()).unwrap();
    let unchanged = sync(root, &db);
    refused(&unchanged, 3);
    assert_eq!(
        unchanged.task_runtime.extra["context_refresh_inputs"],
        blocked.task_runtime.extra["context_refresh_inputs"]
    );
    assert_eq!(fs::read(&contract).unwrap(), before);
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]), head);
    fs::write(&inventory, saved).unwrap();
    assert_eq!(sync(root, &db).state, "todo");
}
