//! Budget diagnostics and recovery when the configured review limit changes.
use super::*;
use crate::coordinator::engine::{build_advance_actions, AdvanceTaskAction};
use serde_json::json;

#[test]
fn correction_diagnostics_follow_the_planner_across_limit_changes() {
    for (used, max, eligible) in [(1, 1, true), (2, 1, false), (1, 0, false), (0, 0, false)] {
        let mut task: Task = serde_json::from_value(json!({
            "id":"A","state":"changes_requested","worktree":{"branch":"retained"}
        }))
        .unwrap();
        for _ in 0..used {
            task.task_runtime.record_review_verdict(false);
        }
        let plan = |task: &Task, limit| {
            build_advance_actions(
                &json!({"tasks":[task]}),
                &Default::default(),
                "",
                limit,
                &Default::default(),
                false,
            )
            .unwrap()
        };
        let reason = ensure_review_available(&task, Some(max))
            .unwrap_err()
            .to_string();
        assert_eq!(ensure_resume_available(&task, Some(max)).is_ok(), eligible);
        assert_eq!(
            reason.contains("correction remains eligible"),
            eligible,
            "{reason}"
        );
        if eligible {
            assert!(matches!(
                plan(&task, Some(max)).as_slice(),
                [AdvanceTaskAction::RunPhase { mode: "fix", .. }]
            ));
            continue;
        }

        assert!(matches!(
            plan(&task, Some(max)).as_slice(),
            [AdvanceTaskAction::BlockReviewBudget { .. }]
        ));
        let message = block(&mut task, max, "now");
        assert!(reason.contains(&message));
        assert!(message.contains("correction is blocked"));
        assert!(message.contains(&format!("Set max_review_cycles to {}", used.max(1))));
        assert_eq!(task.current_phase(), "fix");
        if let Some(usage) = &task.task_runtime.review_usage {
            assert!(!usage.summary().contains("correction eligible"));
            assert!(usage.summary().contains("correction blocked"));
        }
        // Also refresh stale advice written by versions before this fix.
        task.task_runtime.last_error = Some("the requested correction remains eligible".into());
        assert!(reconsider(&mut task, Some(max), "later"));
        assert_eq!(task.task_runtime.last_error.as_ref(), Some(&message));
        assert!(!reconsider(&mut task, Some(max), "later"));
        assert!(ensure_resume_available(&task, Some(max)).is_err());

        for restored in [Some(used.max(1)), None] {
            let mut retained = task.clone();
            assert!(ensure_resume_available(&retained, restored).is_ok());
            assert!(reconsider(&mut retained, restored, "later"));
            assert_eq!(retained.branch(), Some("retained"));
            assert_eq!(retained.task_runtime.reviews_used(), used);
            assert!(retained.task_runtime.last_error.is_none());
            assert!(retained.task_runtime.last_error_origin.is_none());
            assert!(!reconsider(&mut retained, restored, "later"));
            assert!(matches!(
                plan(&retained, restored).as_slice(),
                [AdvanceTaskAction::RunPhase { mode: "fix", .. }]
            ));
        }
    }
}

#[test]
fn raising_the_cap_cannot_clear_a_different_stop_or_refund_reserved_slots() {
    let mut task: Task = serde_json::from_value(json!({
        "id":"A","state":"changes_requested","task_runtime":{"review_cycles":1}
    }))
    .unwrap();
    reserve(&mut task, Some(3), 2).unwrap();
    block(&mut task, 1, "now");
    assert!(reconsider(&mut task, Some(2), "later"));
    assert_eq!(task.task_runtime.reviews_used(), 3);
    assert_eq!(task.state, "blocked");
    let mut waiting = task.clone();
    waiting
        .task_runtime
        .extra
        .insert("decision_wait".into(), json!("pending"));
    assert!(!reconsider(&mut waiting, Some(3), "later"));
    task.task_runtime.last_error_origin = Some("phase_runner".into());
    assert!(!reconsider(&mut task, Some(3), "later"));
    assert_eq!(task.state, "blocked");
}
