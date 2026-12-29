//! Exercise the real decision store, Git checkpoint and TUI routing. Use
//! the same offline queued-PRD fixture as the supervisor restart tests.
#[path = "../../../cli/tests/support/handoff/fixture.rs"]
mod handoff;
#[path = "../../../cli/src/test_support/skills.rs"]
mod skills;

use super::*;
use crate::{
    handle_key,
    workspace_tests::{fixture, render, text},
};
use macc_core::{coordinator_storage::CoordinatorStorage, fs_lock::AdvisoryLock};
use KeyCode::*;

#[test]
fn inbox_review_follows_the_selected_worker_and_rechecks_before_resume() {
    let (dir, mut state) = fixture();
    let root = dir.path();
    let db = handoff::setup(root);
    let code = root.join(".macc/worktree/worker-01/code.txt");
    std::fs::write(&code, "retained after checkpoint\n").unwrap();
    let mut snapshot = db.load_snapshot().unwrap();
    let sibling = snapshot
        .registry
        .tasks
        .iter_mut()
        .find(|t| t.id == "B")
        .unwrap();
    sibling.state = "todo".into();
    db.save_snapshot(&snapshot).unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    state.decision_center.snapshot = Some(dm::poll_snapshot(root).unwrap());
    let targets = state.decision_center.retained_reviews();
    assert_eq!(targets.len(), 1);
    let target = &targets[0];
    let (id, sha) = target.item.review_binding().unwrap();
    assert_eq!(
        target.item.review_impact(root, &target.job).unwrap(),
        dm::ResumeImpact::Worker
    );
    let wait = |state: &mut crate::state::AppState| {
        let start = Instant::now();
        let review = state.checkpoint_review.as_mut().expect("review modal");
        assert_eq!((&*review.id, &*review.sha), (id, sha));
        while !review.can_confirm() {
            review.poll();
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    for key in [Char('I'), Char('4'), Enter] {
        handle_key(&mut state, key);
    }
    assert!(crate::command_catalog::resolve(&state, Char('c'), false).is_none());
    wait(&mut state);
    assert!(text(&render(&state, 80, 24)).contains("Worker only"));
    handle_key(&mut state, Char('d'));
    let screen = text(&render(&state, 140, 45));
    assert!(screen.contains("+retained after checkpoint"), "{screen}");
    std::fs::write(&code, "new edits after preview\n").unwrap();
    handle_key(&mut state, Char('c'));
    assert!(
        state.status_line().unwrap().1.contains("changed"),
        "{:?}",
        state.status_line()
    );
    assert_eq!(
        std::fs::read_to_string(&code).unwrap(),
        "new edits after preview\n"
    );
    assert!(state.coordinator_running_command.is_none());

    // Restore the exact bytes, then remove the independent runnable sibling.
    std::fs::write(&code, "retained after checkpoint\n").unwrap();
    snapshot
        .registry
        .tasks
        .iter_mut()
        .find(|t| t.id == "B")
        .unwrap()
        .state = "merged".into();
    db.save_snapshot(&snapshot).unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    state.decision_center.snapshot = Some(dm::poll_snapshot(root).unwrap());
    handle_key(&mut state, Char('3'));
    let history = state.decision_center.inbox_rows(true);
    let decision = state.decision_center.snapshot.as_ref().unwrap()["supervisor_responses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == target.job)
        .unwrap()["decision_id"]
        .clone();
    let index = history.iter().position(|d| decision == d.id).unwrap();
    for _ in 0..index {
        handle_key(&mut state, Down);
    }
    handle_key(&mut state, Enter);
    assert!(text(&render(&state, 110, 34)).contains("[r] Review retained diff"));
    handle_key(&mut state, Char('r'));
    wait(&mut state);
    assert!(text(&render(&state, 110, 34)).contains("Coordinator start blocked"));
    handle_key(&mut state, Esc);
    assert!(state.decision_center.open);
    assert!(state.checkpoint_review.is_none());
    handle_key(&mut state, Char('r'));
    wait(&mut state);
    // Allow real checkpoint confirmation but fence off subprocess creation.
    let _hold = AdvisoryLock::acquire(
        &root.join(".macc/state/supervisor-intervention.lock"),
        Duration::ZERO,
        "hold launch for test",
    )
    .unwrap();
    handle_key(&mut state, Char('c'));
    assert!(!state.decision_center.open, "{:?}", state.status_line());
    assert!(state.checkpoint_review.is_none());
    dm::refresh_supervised_resume(root).unwrap();
    state.decision_center.snapshot = Some(dm::poll_snapshot(root).unwrap());
    assert!(state.decision_center.retained_reviews().is_empty());
    assert!(!root.join(".macc/launches").exists());
}
