use super::*;
use crate::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
use crate::service::coordinator_workflow::{
    coordinator_block_task, coordinator_sync_unmerged_branches,
};
use crate::ProjectPaths;
use std::{
    fs, thread,
    time::{Duration, Instant},
};

fn fixture() -> (tempfile::TempDir, SqliteStorage) {
    let temp = repo();
    let root = temp.path();
    git(root, &["switch", "-qc", "release"]);
    commit(
        root,
        "delivery",
        "changes",
        "feat: TASK-001 - delivery\n\n[macc:task TASK-001]",
    );
    git(root, &["switch", "-q", "main"]);
    let paths = ProjectPaths::from_root(root);
    let store = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let tasks = TaskRegistry::from_value(&json!({"tasks":[
        {"id":"TASK-001","state":"todo"},
        {"id":"TASK-002","state":"todo"},
        {"id":"TASK-003","state":"blocked","dependencies":["TASK-001"],
         "task_runtime":{"last_error_code":"E905"}}
    ]}))
    .unwrap();
    store.replace_registry(&tasks).unwrap();
    (temp, store)
}

fn sync(root: &Path) -> Result<Vec<SyncBranchResult>> {
    coordinator_sync_unmerged_branches(
        &ProjectPaths::from_root(root),
        None,
        &Default::default(),
        None,
    )
}

fn block(root: &Path, id: &str) {
    coordinator_block_task(
        &ProjectPaths::from_root(root),
        None,
        &Default::default(),
        id,
        "hold",
        "approval",
        None,
    )
    .unwrap();
}

// Only the private worktree is detached. Git waits while a second
// connection commits the operator edit, without modifying MACC itself.
fn during_merge(root: &Path, edit: impl FnOnce()) -> Vec<SyncBranchResult> {
    install_hook(
        root,
        "post-merge",
        r#"
        git symbolic-ref -q HEAD >/dev/null && exit 0
        dir=$(git rev-parse --path-format=absolute --git-common-dir)
        touch "$dir/ready"
        for i in $(seq 200); do
            test ! -f "$dir/continue" || exit 0
            sleep .05
        done
    "#,
    );
    thread::scope(|scope| {
        let worker = scope.spawn(|| sync(root));
        let started = Instant::now();
        while !root.join(".git/ready").exists() {
            assert!(
                !worker.is_finished() && started.elapsed() < Duration::from_secs(15),
                "private merge not observed"
            );
            thread::sleep(Duration::from_millis(10));
        }
        edit();
        fs::write(root.join(".git/continue"), "").unwrap();
        worker.join().unwrap().unwrap()
    })
}

#[test]
fn concurrent_block_insert_and_reassignment_survive_publication() {
    for change in ["block", "insert", "reassign"] {
        let (temp, store) = fixture();
        let root = temp.path();
        let mut observed = None;
        let results = during_merge(root, || {
            let mut live = store.load_registry().unwrap();
            match change {
                "block" => block(root, "TASK-002"),
                "insert" => {
                    let mut added = live.find_task("TASK-002").unwrap().clone();
                    added.id = "TASK-004".into();
                    live.tasks.push(added);
                    store.replace_registry(&live).unwrap();
                }
                _ => {
                    let b = live.find_task_mut("TASK-002").unwrap();
                    b.assignee = Some(json!("worker-02"));
                    b.state = "claimed".into();
                    b.task_runtime.claim_id = Some("new-claim".into());
                    store.replace_registry(&live).unwrap();
                }
            }
            observed = Some(store.load_registry().unwrap());
        });
        assert_eq!(results[0].status, SyncBranchStatus::Merged, "{results:?}");
        let after = store.load_registry().unwrap();
        assert_eq!(after.find_task("TASK-001").unwrap().state, "merged");
        assert_eq!(after.find_task("TASK-003").unwrap().state, "todo");
        let during = observed.unwrap();
        if change == "block" {
            assert_eq!(during.find_task("TASK-002").unwrap().state, "blocked");
        }
        for id in ["TASK-002", "TASK-004"] {
            assert_eq!(during.find_task(id), after.find_task(id), "{change}");
        }
    }
}

#[test]
fn blocking_delivery_during_private_merge_prevents_publication() {
    let (temp, store) = fixture();
    let root = temp.path();
    let base = git(root, &["rev-parse", "main"]);
    let results = during_merge(root, || block(root, "TASK-001"));
    assert_ne!(results[0].status, SyncBranchStatus::Merged);
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert_eq!(
        store
            .load_registry()
            .unwrap()
            .find_task("TASK-001")
            .unwrap()
            .state,
        "blocked"
    );
}

fn fail_registry_commit(root: &Path, store: &SqliteStorage) {
    store
        .open()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_update BEFORE UPDATE ON tasks
        WHEN NEW.task_id='TASK-001' AND NEW.state='merged'
        BEGIN SELECT RAISE(ABORT,'injected conflict'); END;",
        )
        .unwrap();
    let err = sync(root).unwrap_err();
    assert!(err.to_string().contains("injected conflict"), "{err}");
    assert_eq!(
        store
            .load_registry()
            .unwrap()
            .find_task("TASK-001")
            .unwrap()
            .state,
        "todo"
    );
    store
        .open()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_update")
        .unwrap();
}

#[test]
fn replay_never_overwrites_a_new_block_on_the_published_task() {
    let (temp, store) = fixture();
    let root = temp.path();
    fail_registry_commit(root, &store);
    let published = git(root, &["rev-parse", "main"]);
    block(root, "TASK-001");
    let err = sync(root).unwrap_err();
    assert!(err.to_string().contains("TASK-001 changed"), "{err}");
    assert_eq!(
        store
            .load_registry()
            .unwrap()
            .find_task("TASK-001")
            .unwrap()
            .state,
        "blocked"
    );
    assert!(root.join(".macc/state/sync-publication.json").exists());
    assert_eq!(git(root, &["rev-parse", "main"]), published);
}

#[test]
fn published_merge_survives_failed_registry_commit_and_receipt_replay() {
    let (temp, store) = fixture();
    let root = temp.path();
    let path = root.join(".macc/state/sync-publication.json");
    fail_registry_commit(root, &store);
    let receipt = fs::read(&path).unwrap();
    let published = git(root, &["rev-parse", "main"]);
    assert_eq!(git(root, &["show", "main:delivery"]), "changes");
    git(root, &["branch", "-D", "release"]);
    block(root, "TASK-002");
    sync(root).unwrap();
    let live = store.load_registry().unwrap();
    assert_eq!(live.find_task("TASK-001").unwrap().state, "merged");
    assert_eq!(live.find_task("TASK-002").unwrap().state, "blocked");
    assert!(!path.exists());
    // Also simulate a crash between SQLite COMMIT and unlink.
    fs::write(&path, receipt).unwrap();
    sync(root).unwrap();
    assert_eq!(store.load_registry().unwrap(), live);
    assert!(!path.exists());
    assert_eq!(git(root, &["rev-parse", "main"]), published);
}
