use super::*;
use crate::workspace_tests::{fixture, render, text};

#[test]
fn diff_is_visible_before_confirmation_and_d_toggles_context() {
    let (_dir, mut state) = fixture();
    state.checkpoint_review = Some(CheckpointReview::new(
        "retained".into(),
        "digest".into(),
        "Checkpoint needs review".into(),
        Ok("--- a/code.txt\n+++ b/code.txt\n-old\n+retained\nUntracked paths:\nnotes.txt".into()),
    ));
    let screen = text(&render(&state, 100, 30));
    assert!(screen.contains("Checkpoint needs review"));
    assert!(screen.contains("+retained"));
    assert!(screen.contains("notes.txt"));
    crate::handle_key(&mut state, KeyCode::Char('d'));
    let screen = text(&render(&state, 100, 30));
    assert!(!screen.contains("Checkpoint needs review"));
    assert!(screen.contains("+retained"));
    let review = state.checkpoint_review.as_ref().unwrap();
    assert_eq!(review.sha, "digest");
    assert!(state.coordinator_running_command.is_none());
    crate::handle_key(&mut state, KeyCode::Enter);
    assert!(state.checkpoint_review.is_none());
    assert!(state.coordinator_running_command.is_none());
}

#[test]
fn small_terminal_can_scroll_to_end_and_back_without_confirming() {
    let (_dir, mut state) = fixture();
    state.checkpoint_review = Some(CheckpointReview::new(
        "retained".into(),
        "digest".into(),
        "Review start".into(),
        Ok(format!(
            "{}\nUntracked paths: last-note.txt",
            "+changed\n".repeat(90)
        )),
    ));
    render(&state, 60, 22);
    crate::handle_key(&mut state, KeyCode::PageDown);
    assert!(state.checkpoint_review.as_ref().unwrap().scroll > 0);
    crate::handle_key(&mut state, KeyCode::End);
    assert!(text(&render(&state, 60, 22)).contains("last-note.txt"));
    crate::handle_key(&mut state, KeyCode::Home);
    assert!(text(&render(&state, 60, 22)).contains("Review start"));
    assert!(state.coordinator_running_command.is_none());
    crate::handle_key(&mut state, KeyCode::Esc);
    assert!(state.checkpoint_review.is_none());
}

#[test]
fn failed_or_stale_preview_cannot_confirm() {
    let (_dir, mut state) = fixture();
    state.checkpoint_review = Some(CheckpointReview::new(
        "retained".into(),
        "old-digest".into(),
        "Keep work?".into(),
        Err(macc_core::MaccError::Validation(
            "Source changed; preview again".into(),
        )),
    ));
    let screen = text(&render(&state, 100, 30));
    assert!(screen.contains("Confirmation disabled"));
    assert!(crate::command_catalog::resolve(&state, KeyCode::Char('c'), false).is_none());
    crate::handle_key(&mut state, KeyCode::Char('c'));
    state.confirm_checkpoint_resume();
    assert!(state.checkpoint_review.is_some());
    assert!(state.coordinator_running_command.is_none());
}
