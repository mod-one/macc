use super::*;
use crate::session_store::checkpoints::recovery::tests::request_for;

fn current_id(root: &Path) -> String {
    let (db, a) = db::active(root).unwrap();
    latest(&db, &a.project_id, "A", "performer")
        .unwrap()
        .unwrap()
        .id
}

// The launch gate has read the handoff but has not yet validated its snapshot.
// Publish the worker's invocation without touching the response journal.
fn overlap(f: &Fixture, after_prepare: impl FnOnce(&PreparedContext)) -> crate::Result<()> {
    let root = f.root.path();
    let before = observation(f);
    let old = current_id(root);
    assert_eq!(get(root, &old).unwrap().reason, "verified_git_handoff");
    let (started, ready) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    std::thread::scope(|scope| {
        let gate = scope.spawn(move || {
            git_state::ON_SCAN.set(Some(Box::new(move || {
                started.send(()).unwrap();
                stalled.recv_timeout(TIMEOUT).unwrap();
            })));
            dm::check_applied_response_launch(root)
        });
        ready.recv_timeout(TIMEOUT).unwrap();
        let prepared = prepare(root, &request_for(root, &f.worker)).unwrap();
        let new = prepared.checkpoint_id.clone().unwrap();
        assert_eq!(get(root, &new).unwrap().reason, "invocation_started");
        assert_ne!(old, new);
        assert_eq!(current_id(root), new);
        assert_eq!(observation(f), before);
        assert!(matches!(reconcile(root, &old, None),
            Err(crate::MaccError::CheckpointSuperseded { id, current_id }) if id == old && current_id == new));
        after_prepare(&prepared);
        release.send(()).unwrap();
        gate.join().unwrap()
    })
}

#[test]
fn preparation_published_during_preview_keeps_launch_ready() {
    let f = ready();
    let before = observation(&f);
    overlap(&f, |_| {}).unwrap();
    assert_eq!(observation(&f), before);
    assert!(!before.blocks_launch);
}

#[test]
fn unverified_claim_during_preparation_remains_fenced() {
    let f = ready();
    let err = overlap(&f, |_| {
        let mut snapshot = f.storage().load_snapshot().unwrap();
        snapshot
            .registry
            .find_task_mut("A")
            .unwrap()
            .task_runtime
            .claim_id = Some("unverified".into());
        f.storage().save_snapshot(&snapshot).unwrap();
    })
    .unwrap_err();
    assert!(err.to_string().contains("retained claim"), "{err}");
    let item = observation(&f);
    assert_eq!(item.status, "blocked");
    assert!(item.blocks_launch);
    assert!(dm::check_applied_response_launch(f.root.path())
        .unwrap_err()
        .to_string()
        .contains("retained claim"));
}

#[test]
fn edited_work_after_preparation_requires_current_checkpoint_review() {
    let f = ready();
    overlap(&f, |_| {
        std::fs::write(f.worker.join("evidence.txt"), "foreign").unwrap()
    })
    .unwrap_err();
    let item = observation(&f);
    assert_eq!(item.status, "needs_review");
    assert_eq!(item.checkpoint_id, Some(current_id(f.root.path())));
    assert!(item.blocks_launch);
}

#[test]
fn fresh_acknowledgement_wins_over_stale_preview() {
    let f = ready();
    let root = f.root.path();
    overlap(&f, |_| {
        let policy = dm::policy(root).unwrap();
        let mut store = dm::Store::open(root).unwrap();
        let plan = store.plan(&f.plan.id).unwrap();
        let (ctx, _) = store
            .issue(&plan, "A", "new-dev", "dev", &f.worker, &policy)
            .unwrap();
        store
            .issued(&plan.id, "new-dev", "dev", &ctx.render(), &policy)
            .unwrap();
        store
            .complete(
                &plan.id,
                "new-dev",
                "dev",
                &format!("MACC_DECISION_ACK: {}", ctx.context_digest),
                &policy,
            )
            .unwrap();
    })
    .unwrap();
    assert_eq!(observation(&f).status, "context_acknowledged");
}

#[test]
fn repeated_preparations_have_a_bounded_retryable_wait() {
    fn compete(root: PathBuf, worker: PathBuf, n: usize) {
        git_state::ON_SCAN.set(Some(Box::new(move || {
            prepare(&root, &request_for(&root, &worker)).unwrap();
            if n < 3 {
                compete(root, worker, n + 1);
            }
        })));
    }
    let f = ready();
    let root = f.root.path();
    compete(root.to_owned(), f.worker.clone(), 1);
    let err = dm::check_applied_response_launch(root).unwrap_err();
    assert!(
        err.to_string()
            .contains(crate::prd_queue::reporting::RESOURCE_WAIT),
        "{err}"
    );
    assert!(git_state::ON_SCAN.take().is_none());
    let item = observation(&f);
    assert_eq!(item.status, "waiting_resource");
    assert_eq!(item.checkpoint_id, Some(current_id(root)));
    dm::check_applied_response_launch(root).unwrap();
    assert_eq!(observation(&f).status, "ready");
}

#[test]
fn new_lease_defers_launch_until_release() {
    let f = ready();
    let root = f.root.path();
    let mut lease = None;
    overlap(&f, |prepared| {
        lease = Some(crate::session_store::checkpoints::tests::claim(
            root,
            &request_for(root, &f.worker),
            prepared,
        ));
    })
    .unwrap_err();
    let item = observation(&f);
    assert_eq!(item.status, "waiting_resource");
    assert!(item.reason.unwrap().contains("active lease"));
    release(root, &lease.unwrap().key, true).unwrap();
    dm::check_applied_response_launch(root).unwrap();
}

#[test]
fn revoked_decision_cannot_authorize_concurrent_preparation() {
    let f = ready();
    let root = f.root.path();
    let before = observation(&f);
    overlap(&f, |_| {
        let mut store = dm::Store::open(root).unwrap();
        let decision = store.decision(&f.response.job.decision_id).unwrap();
        store
            .revoke(
                &decision.id,
                decision.version,
                "Human",
                "Withdraw the exception",
            )
            .unwrap();
    })
    .unwrap_err();
    // A changed plan cannot publish an observation from the older authority.
    assert_eq!(observation(&f), before);
    dm::refresh_supervised_resume(root).unwrap();
    assert_eq!(observation(&f).status, "superseded");
}
