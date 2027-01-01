#![cfg(test)]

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

fn publication_cycle(paths: usize, readers: usize, latency: Duration) {
    let tmp = fixture();
    let root = tmp.path();
    // Two tracked paths already exist. Include both indexed and new files.
    for i in 2..paths {
        std::fs::write(root.join(format!("evidence-{i:05}")), b"evidence").unwrap();
        if i == paths / 2 {
            git_state::git(root, &["add", "."]).unwrap();
        }
    }
    let sample = |expected| {
        let (operation, count, stamp, held) = authority_lock::SAMPLE.take().unwrap();
        assert_eq!(operation, expected);
        assert_eq!(count, paths);
        assert!(held >= stamp && !stamp.is_zero());
        if readers != 0 {
            println!(
                "{operation} paths={count} readers={readers} delay_us={} stamp_us={} held_us={}",
                latency.as_micros(),
                stamp.as_micros(),
                held.as_micros()
            );
        }
    };
    authority_lock::SAMPLE.take();
    if readers != 0 {
        git_state::identities::PROFILE.set(Some((readers, latency)));
    }
    let request = context(root, "A", "performer", "fake");
    let prepared = prepare(root, &request).unwrap();
    sample("checkpoint-prepare");
    let lease = claim(root, &request, &prepared);
    sample("session-acquire");
    let finished = finish(root, &finishing(&lease)).unwrap();
    sample("checkpoint-finish");
    release(root, &lease.key, true).unwrap();
    let preview = reconcile(root, &finished.id, None).unwrap();
    assert!(authority_lock::SAMPLE.take().is_none());
    let applied = reconcile(root, &finished.id, preview["current_sha256"].as_str()).unwrap();
    assert_eq!(applied["applied"], true);
    sample("checkpoint-apply");
    git_state::identities::PROFILE.take();
}

#[test]
fn publication_observations_cover_each_operation_and_count_paths() {
    publication_cycle(259, 0, Duration::ZERO);
}

#[test]
#[ignore = "opt-in authority hold measurements with simulated storage latency"]
fn measure_publication_by_path_count() {
    for paths in [256, 2048] {
        for latency in [Duration::ZERO, Duration::from_millis(1)] {
            for readers in [1, 4] {
                publication_cycle(paths, readers, latency);
            }
        }
    }
}

#[test]
fn parallel_publication_rejects_changes_in_every_slice() {
    let tmp = fixture();
    let root = tmp.path();
    let request = context(root, "A", "performer", "fake");
    for i in 0..257 {
        std::fs::write(root.join(format!("item-{i:03}")), b"first").unwrap();
    }
    for i in [0, 76, 158, 256] {
        let file = root.join(format!("item-{i:03}"));
        git_state::ON_SCAN.set(Some(Box::new(move || {
            std::fs::write(file, b"changed during scan").unwrap()
        })));
        let e = prepare(root, &request).unwrap_err();
        assert!(e.to_string().contains("changed during capture"), "{e}");
        assert!(inspect(root).unwrap().checkpoints.is_empty());
    }
}

#[test]
fn reused_checkout_does_not_lend_its_capture_or_session_to_the_merged_task() {
    use crate::coordinator::{model::TaskRegistry, worker_activity::ensure_available};
    let temp = fixture();
    let root = temp.path();
    let other = root.join("worker-01");
    let mut registry = TaskRegistry::from_value(&serde_json::json!({"tasks":[
        {"id":"OLD","state":"merged","worktree":{"worktree_path":root},
         "exclusive_resources":["code"],"task_runtime":{"claim_id":"old"}},
        {"id":"B","state":"claimed","worktree":{"worktree_path":root},
         "exclusive_resources":["docs"],"task_runtime":{"claim_id":"current","run_id":"run","coordinator_epoch":4}},
        {"id":"VERIFY","state":"changes_requested","worktree":{"worktree_path":other},
         "exclusive_resources":["code"],"task_runtime":{"claim_id":"fix","current_phase":"fix"}}
    ]}))
    .unwrap();
    registry.recompute_resource_locks("now");
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    let verify = &registry.tasks[2];
    let spec = &registry.tasks[1];
    let mut capture = reservation::Capture::start(root, "B").unwrap();
    capture.reserve_owned(root, root).unwrap();
    ensure_available(root, &registry, verify).unwrap();
    assert!(ensure_available(root, &registry, spec)
        .unwrap_err()
        .to_string()
        .contains("checkpoint capture"));
    drop(capture);
    let request = context(root, "B", "performer", "fake");
    let prepared = prepare(root, &request).unwrap();
    let lease = acquire(root, &acquisition_request(&request, &prepared)).unwrap();
    ensure_available(root, &registry, verify).unwrap();
    assert!(ensure_available(root, &registry, spec)
        .unwrap_err()
        .to_string()
        .contains("session lease"));
    let mut stale = registry.clone();
    stale.tasks[1].task_runtime.claim_id = Some("later".into());
    assert!(ensure_available(root, &stale, verify)
        .unwrap_err()
        .to_string()
        .contains("unverified"));
    let (db, _) = db::active(root).unwrap();
    db.execute("UPDATE session_requests SET generation=generation+1", [])
        .unwrap();
    assert!(ensure_available(root, &registry, verify)
        .unwrap_err()
        .to_string()
        .contains("unverified"));
    db.execute("UPDATE session_requests SET generation=generation-1", [])
        .unwrap();
    drop(db);
    release(root, &lease.key, true).unwrap();
    ensure_available(root, &registry, spec).unwrap();
    let mut newer = registry.clone();
    newer.tasks[1].task_runtime.coordinator_epoch = Some(5);
    assert!(ensure_available(root, &newer, &newer.tasks[1]).is_err());
    newer.recompute_resource_locks("later");
    ensure_available(root, &newer, &newer.tasks[1]).unwrap();
}
