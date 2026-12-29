use super::*;
use std::time::Duration;

fn inspect(
    root: &Path,
    id: &str,
    applying: bool,
    after_scan: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let captured = scan(root, id, applying, ReconcileMode::Operator)?;
    after_scan()?;
    captured
        .pending
        .publication(root, id, captured.reviewed.as_ref())?;
    Ok(())
}

#[test]
fn slow_apply_allows_other_task_lookup_and_excludes_conflicting_launches() {
    use crate::session_store::{self, AcquireRequest};
    use std::sync::mpsc;
    let (tmp, id, request) = super::super::tests::setup();
    let root = tmp.path();
    let other = crate::session_store::checkpoints::tests::context(root, "B", "performer", "fake-b");
    assert!(prepare(root, &other).unwrap().checkpoint_id.is_some());
    let preview = reconcile(root, &id, None).unwrap();
    let expected = preview["current_sha256"].as_str().unwrap();
    let source = root.join(".macc/worktree/worker-02");
    let target = root.join(".macc/worktree/worker-01");
    let (started, ready) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    // Hold the real Git scan until B has made its ordinary eight-second
    // lookup. If A holds authority, the lookup times out before release.
    std::thread::scope(|scope| {
        let id = id.as_str();
        let apply = scope.spawn(move || {
            git_state::ON_SCAN.set(Some(Box::new(move || {
                started.send(()).unwrap();
                stalled.recv_timeout(Duration::from_secs(20)).unwrap();
            })));
            reconcile(root, id, Some(expected))
        });
        ready.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(has_task_checkpoint(root, "B").unwrap());
        let busy = crate::prd_queue::reporting::RESOURCE_WAIT;
        assert!(prepare(root, &request)
            .err()
            .unwrap()
            .to_string()
            .contains(busy));
        let grant = session_store::acquire(
            root,
            &AcquireRequest {
                identity: request.identity.clone(),
                request_id: uuid::Uuid::new_v4().to_string(),
                owner_pid: std::process::id() as i64,
                preferred_provider_id: None,
                generate_provider_id: true,
                checkpoint_id: Some(id.to_owned()),
            },
        );
        assert!(grant.err().unwrap().to_string().contains(busy));
        for worker in [&source, &target] {
            assert!(session_store::worktree_leased(root, worker.to_str().unwrap()).unwrap());
            assert!(verify_launch(root, "B", "dev", worker)
                .unwrap_err()
                .to_string()
                .contains(busy));
        }
        assert!(verify_launch(root, "A", "dev", root)
            .unwrap_err()
            .to_string()
            .contains(busy));
        release.send(()).unwrap();
        let published = apply.join().unwrap().unwrap();
        assert_eq!(published["applied"], true);
        assert_ne!(published["checkpoint"], id);
    });
    assert!(idle_worktrees(root, &[&source, &target]).unwrap().is_some());
    verify_launch(root, "A", "dev", &target).unwrap();
}

#[test]
fn applying_releases_authority_and_detects_concurrent_worker_edit() {
    let (tmp, id, _) = super::super::tests::setup();
    let root = tmp.path();
    let worker = get(root, &id).unwrap().worktree;
    let result = inspect(root, &id, true, || {
        let _guard = lock_with_timeout(root, Duration::ZERO)?;
        std::fs::write(Path::new(&worker).join("late-edit.txt"), "concurrent edit").unwrap();
        Ok(())
    });
    assert!(matches!(result,Err(e) if e.to_string().contains("changed during capture")));
    assert!(idle_worktrees(root, &[Path::new(&worker)])
        .unwrap()
        .is_some());
}

#[test]
fn publication_rejects_a_changed_ignored_specification() {
    let (tmp, id, _) = super::super::tests::setup();
    let root = tmp.path();
    let worker = root.join(".macc/worktree/worker-01");
    let spec = worker.join(".macc/local.txt");
    std::fs::create_dir_all(spec.parent().unwrap()).unwrap();
    std::fs::write(&spec, "first").unwrap();
    let path = root.join("prd.json");
    let mut prd: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    prd["tasks"][0]["source_refs"] = json!(["spec:.macc/local.txt"]);
    std::fs::write(path, prd.to_string()).unwrap();
    let result = inspect(root, &id, true, || {
        std::fs::write(&spec, "changed").unwrap();
        Ok(())
    });
    assert!(matches!(result,Err(e) if e.to_string().contains("binding changed")));
}

#[test]
fn publication_rejects_replaced_attempt_and_changed_checkpoint_state() {
    use crate::coordinator_storage::{CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage};
    let (tmp, id, _) = super::super::tests::setup();
    let root = tmp.path();
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    ));
    let result = inspect(root, &id, true, || {
        let mut snapshot = storage.load_snapshot()?;
        snapshot.registry.tasks[0].task_runtime.claim_id = Some("new-attempt".into());
        storage.save_snapshot(&snapshot)?;
        Ok(())
    });
    assert!(matches!(result,Err(e) if e.to_string().contains("binding changed")));
    let result = inspect(root, &id, true, || {
        let _guard = lock_with_timeout(root, Duration::ZERO)?;
        let (db, _) = db::active(root)?;
        sql(db.execute(
            "UPDATE task_checkpoints SET validation_state='needs_reconciliation' WHERE id=?1",
            [&id],
        ))?;
        Ok(())
    });
    assert!(matches!(result,Err(e) if e.to_string().contains("Checkpoint changed")));
}

#[test]
fn preview_releases_session_lock_and_rejects_concurrent_retirement() {
    let (tmp, id, _) = super::super::tests::setup();
    let result = inspect(tmp.path(), &id, false, || {
        let root = tmp.path();
        let _guard = lock_with_timeout(root, Duration::ZERO)?;
        let (db, _) = db::active(root)?;
        db.execute(
            "UPDATE task_checkpoints SET validation_state='retired' WHERE id=?1",
            [&id],
        )
        .unwrap();
        Ok(())
    });
    assert!(matches!(result,Err(e) if e.to_string().contains("retired")));
}

#[test]
fn retry_revision_ignores_lease_renewal_but_detects_availability_and_checkpoint_changes() {
    let rows = json!([
        {"id":"checkpoint", "sha256":"before"},
        {"lease_owner_pid":42, "heartbeat_at":1, "expires_at":2, "recovery_ready":false}
    ]);
    let first = retry_revision(rows.clone());
    let mut changed = rows;
    changed[1]["heartbeat_at"] = json!(2);
    changed[1]["expires_at"] = json!(3);
    assert_eq!(first, retry_revision(changed.clone()));
    changed[1]["recovery_ready"] = json!(true);
    assert_ne!(first, retry_revision(changed.clone()));
    changed[1]["recovery_ready"] = json!(false);
    changed[0]["sha256"] = json!("after");
    assert_ne!(first, retry_revision(changed));
}

#[test]
fn unassigned_worker_evidence_can_renew_a_retry() {
    let (tmp, id, _) = super::super::tests::setup();
    let root = tmp.path();
    let worker = get(root, &id).unwrap().worktree;
    let mut registry = maintenance::registry(root).unwrap();
    let task = registry.find_task_mut("A").unwrap();
    task.worktree = None;
    task.task_runtime.last_worktree_path = Some(worker.clone());
    let initial = retry_inputs(root, task);
    assert_eq!(initial, retry_inputs(root, task));
    std::fs::write(Path::new(&worker).join("evidence.txt"), "new").unwrap();
    assert_ne!(initial, retry_inputs(root, task));
}

#[test]
fn checkpoint_retries_track_only_the_retained_contract_owner_and_intent() {
    use crate::{coordinator::scoped_prd::NAME, project_ownership, ProjectPaths};
    let (tmp, id, _) = super::super::tests::setup();
    let root = tmp.path();
    let worker = get(root, &id).unwrap().worktree;
    let paths = ProjectPaths::from_root(Path::new(&worker));
    let mut registry = maintenance::registry(root).unwrap();
    let task = registry.find_task_mut("A").unwrap();
    task.worktree = None;
    task.task_runtime.last_worktree_path = Some(worker);
    let key = || retry_ownership(task).unwrap();
    let git_inputs = retry_inputs(root, task);
    let original = key();
    let mut record = project_ownership::read(&paths).unwrap();
    let save =
        |r: &project_ownership::Inventory| project_ownership::save_scoped(&paths, r).unwrap();
    let file = paths
        .root
        .join(".macc/persistent/generated-project-files.json");
    std::fs::write(&file, "{").unwrap();
    let invalid = key();
    assert_ne!(invalid, original);
    std::fs::remove_file(&file).unwrap();
    let missing = key();
    assert_ne!(missing, original);
    assert_ne!(missing, invalid);

    record.protected.insert(NAME.into());
    save(&record);
    let protected = key();
    assert_ne!(protected, original);
    assert_ne!(protected, missing);
    record.protected.remove(NAME);
    record.scoped_write = Some(project_ownership::ScopedWrite {
        task: "A".into(),
        worktree: paths.root.clone(),
        old_sha256: record.files.get(NAME).cloned(),
        new_sha256: "new".into(),
        authority_sha256: "first".into(),
        reviewed: true,
        dispatch: false,
    });
    save(&record);
    let pending = key();
    assert_ne!(pending, original);
    record.scoped_write.as_mut().unwrap().authority_sha256 = "second".into();
    save(&record);
    assert_ne!(key(), pending);
    assert_eq!(git_inputs, retry_inputs(root, task));
    record.scoped_write = None;
    record.protected.insert("unrelated.txt".into());
    record.branches.insert("other".into());
    save(&record);
    assert_eq!(original, key());
}
