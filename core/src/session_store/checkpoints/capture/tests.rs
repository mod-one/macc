use super::*;
use crate::session_store::checkpoints::tests::{claim, context, fixture};
use std::time::Duration;

fn acquisition_request(request: &ContextRequest, prepared: &PreparedContext) -> AcquireRequest {
    AcquireRequest {
        identity: request.identity.clone(),
        request_id: uuid::Uuid::new_v4().to_string(),
        owner_pid: std::process::id().into(),
        preferred_provider_id: None,
        generate_provider_id: true,
        checkpoint_id: prepared.checkpoint_id.clone(),
    }
}

fn finishing(lease: &LeaseGrant) -> FinishRequest {
    FinishRequest {
        key: lease.key.clone(),
        phase: "dev".into(),
        result: "success".into(),
        acknowledged: true,
    }
}

#[test]
fn acquisition_and_finish_release_authority_and_writer_without_losing_fencing() {
    let tmp = fixture();
    let root = tmp.path();
    let request = context(root, "A", "performer", "fake");
    let prepared = prepare(root, &request).unwrap();
    let acquire_request = acquisition_request(&request, &prepared);
    let path = tmp.path().to_owned();
    git_state::ON_SCAN.set(Some(Box::new(move || {
        let _guard = authority_lock::lock_with_timeout(&path, Duration::from_secs(2)).unwrap();
        let (db, _) = db::active(&path).unwrap();
        db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
    })));
    let lease = acquire(root, &acquire_request).unwrap();
    assert!(git_state::ON_SCAN.take().is_none());
    assert_eq!(
        lease.key.lease_token,
        acquire(root, &acquire_request).unwrap().key.lease_token
    );
    let path = tmp.path().to_owned();
    let key = lease.key.clone();
    git_state::ON_SCAN.set(Some(Box::new(move || {
        heartbeat(&path, &key).unwrap();
        assert!(leases::worktree_leased(&path, path.to_str().unwrap()).unwrap());
        assert!(prepare(&path, &context(&path, "B", "performer", "fake"))
            .unwrap_err()
            .to_string()
            .contains(crate::prd_queue::reporting::RESOURCE_WAIT));
    })));
    finish(root, &finishing(&lease)).unwrap();
    assert!(git_state::ON_SCAN.take().is_none());
    release(root, &lease.key, true).unwrap();
}

#[test]
fn finish_refuses_a_released_lease_even_if_its_files_did_not_change() {
    let tmp = fixture();
    let root = tmp.path();
    let request = context(root, "A", "performer", "fake");
    let prepared = prepare(root, &request).unwrap();
    let lease = claim(root, &request, &prepared);
    let path = root.to_owned();
    let key = lease.key.clone();
    git_state::ON_SCAN.set(Some(Box::new(move || release(&path, &key, false).unwrap())));
    assert!(finish(root, &finishing(&lease))
        .unwrap_err()
        .to_string()
        .contains("Stale"));
    assert_eq!(inspect(root).unwrap().checkpoints.len(), 1);
    assert!(!reservation::worker_busy(root, root).unwrap());
}

#[test]
fn changed_files_ignored_references_index_and_checkpoint_abort_publication() {
    let tmp = fixture();
    let root = tmp.path();
    let request = context(root, "A", "performer", "fake");
    let path = root.join("worktree.prd.json");
    let mut prd = git_state::worker_prd(root).unwrap();
    prd["tasks"][0]["source_refs"] = json!([".macc/spec.txt"]);
    std::fs::write(&path, prd.to_string()).unwrap();
    std::fs::write(root.join(".macc/spec.txt"), "first").unwrap();
    for name in ["code.txt", ".macc/spec.txt", "evidence.txt"] {
        let file = root.join(name);
        git_state::ON_SCAN.set(Some(Box::new(move || {
            std::fs::write(file, "changed").unwrap()
        })));
        let e = prepare(root, &request).unwrap_err();
        assert!(e.to_string().contains("changed during capture"), "{e}");
        assert!(inspect(root).unwrap().checkpoints.is_empty());
    }
    let prepared = prepare(root, &request).unwrap();
    let acquire_request = acquisition_request(&request, &prepared);
    let path = root.to_owned();
    git_state::ON_SCAN.set(Some(Box::new(move || {
        git_state::git(&path, &["add", "code.txt"]).unwrap();
    })));
    let e = acquire(root, &acquire_request).unwrap_err();
    assert!(e.to_string().contains("changed during capture"), "{e}");
    let path = root.to_owned();
    git_state::ON_SCAN.set(Some(Box::new(move || {
        let _guard = lock(&path).unwrap();
        let (db, _) = db::active(&path).unwrap();
        db.execute(
            "UPDATE task_checkpoints SET validation_state='needs_reconciliation'",
            [],
        )
        .unwrap();
    })));
    assert!(prepare(root, &request)
        .unwrap_err()
        .to_string()
        .contains("active checkpoint changed"));
    assert_eq!(inspect(root).unwrap().checkpoints.len(), 1);
    assert!(!leases::worktree_leased(root, root.to_str().unwrap()).unwrap());
}

#[test]
fn ownership_uses_committed_rows_even_while_an_authority_writer_is_active() {
    let tmp = fixture();
    let root = tmp.path();
    prepare(root, &context(root, "A", "performer", "fake")).unwrap();
    let before = recovery::revision(root, &["A".into()]).unwrap();
    let _guard = lock(root).unwrap();
    let (db, _) = db::active(root).unwrap();
    db.execute_batch("BEGIN IMMEDIATE; UPDATE task_checkpoints SET validation_state='retired'")
        .unwrap();
    assert!(recovery::has_task_checkpoint(root, "A").unwrap());
    assert_eq!(before, recovery::revision(root, &["A".into()]).unwrap());
    db.execute_batch("COMMIT").unwrap();
    assert!(!recovery::has_task_checkpoint(root, "A").unwrap());
}

#[test]
fn new_reference_tip_or_reassigned_attempt_invalidates_an_unchanged_worker() {
    use crate::coordinator_storage::{CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage};
    let (tmp, id, request) = recovery::tests::setup();
    let root = tmp.path();
    let path = root.to_owned();
    git_state::ON_SCAN.set(Some(Box::new(move || {
        git_state::git(
            &path,
            &["commit", "--allow-empty", "-qm", "reference advanced"],
        )
        .unwrap();
    })));
    let e = prepare(root, &request).unwrap_err();
    assert!(e.to_string().contains("changed during capture"), "{e}");
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    ));
    git_state::ON_SCAN.set(Some(Box::new(move || {
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0].task_runtime.claim_id = Some("new-attempt".into());
        storage.save_snapshot(&snapshot).unwrap();
    })));
    let e = prepare(root, &request).unwrap_err();
    assert!(e.to_string().contains("active checkpoint changed"), "{e}");
    let records = inspect(root).unwrap().checkpoints;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, id);
}
