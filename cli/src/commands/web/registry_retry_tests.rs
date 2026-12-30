//! Exercise the task returned by the native writer and the next scheduler action.
use super::*;

fn retained(phase: &str) -> Case {
    let c = Case::new(1);
    c.set(|a| {
        a.state = "blocked".into();
        let rt = &mut a.task_runtime;
        rt.set_status(RuntimeStatus::Failed);
        rt.current_phase = Some(phase.into());
        rt.last_error = Some("failed".into());
        rt.set_last_error_details("E901", "phase", "failed");
    });
    c
}

#[tokio::test]
async fn retry_and_requeue_preserve_the_owner_across_budget_reconsideration() {
    for action in ["retry", "requeue"] {
        let mut c = retained("fix");
        c.set(|a| {
            let rt = &mut a.task_runtime;
            rt.review_cycles = Some(2);
            rt.last_error_origin = Some("review_budget".into());
        });
        let before = c.task();
        c.request(action, StatusCode::CONFLICT).await;
        assert_eq!(c.task(), before);
        for tool in ["other", "other"] {
            let (code, body) = post(c.app.clone(), "A/reassign", json!({"tool":tool})).await;
            assert_eq!(code, StatusCode::OK, "{body}");
            assert!(body["retryBlockReason"]
                .as_str()
                .unwrap()
                .contains("correction is blocked"));
            let current = c.task();
            assert_eq!(current.tool.as_deref(), Some(tool));
            assert_eq!(current.state, "blocked");
            assert_eq!(current.worktree, before.worktree);
            assert_eq!(current.task_runtime, before.task_runtime);
            c.request(action, StatusCode::CONFLICT).await;
        }
        assert!(c.plan(true).is_empty());
        c.cfg.max_review_cycles = Some(2);
        Case::write_config(c.dir.path(), &c.cfg);
        c.request(action, StatusCode::OK).await;
        let resumed = c.task();
        assert_eq!(resumed.state, "changes_requested");
        assert_eq!(resumed.current_phase(), "fix");
        assert_eq!(resumed.worktree, before.worktree);
        assert_eq!(resumed.task_runtime.claim_id, before.task_runtime.claim_id);
        assert_eq!(resumed.task_runtime.review_cycles, Some(2));
        assert!(matches!(
            c.plan(true).as_slice(),
            [AdvanceTaskAction::RunPhase { mode: "fix", .. }]
        ));
    }
}

#[tokio::test]
async fn failed_runtime_alone_does_not_authorize_retry() {
    for state in [
        "merged",
        "approved",
        "abandoned",
        "claimed",
        "in_progress",
        "todo",
        "changes_requested",
    ] {
        let c = retained("dev");
        c.set(|a| a.state = state.into());
        let before = c.task();
        for action in ["retry", "requeue"] {
            c.request(action, StatusCode::CONFLICT).await;
            assert_eq!(c.task(), before);
        }
    }
    for status in [
        RuntimeStatus::Idle,
        RuntimeStatus::Running,
        RuntimeStatus::Paused,
        RuntimeStatus::PhaseDone,
    ] {
        let c = retained("dev");
        c.set(|a| a.task_runtime.set_status(status));
        c.request("retry", StatusCode::CONFLICT).await;
    }
    let c = retained("review");
    c.set(|a| a.task_runtime.claim_id = None);
    c.request("retry", StatusCode::CONFLICT).await;
    let c = retained("merge");
    c.request("requeue", StatusCode::CONFLICT).await;
}

#[tokio::test]
async fn retained_retry_keeps_the_phase_and_failure_until_execution() {
    for phase in ["dev", "fix", "test", "review"] {
        let c = retained(phase);
        let before = c.task();
        c.request("retry", StatusCode::OK).await;
        let current = c.task();
        assert_eq!(current.worktree, before.worktree);
        assert_eq!(current.task_runtime.claim_id, before.task_runtime.claim_id);
        assert_eq!(current.current_phase(), phase);
        assert_eq!(
            current.task_runtime.last_error_code.as_deref(),
            Some("E901")
        );
        if phase == "dev" {
            assert!(current.is_awaiting_same_worktree_retry());
        } else {
            assert!(
                matches!(c.plan(false).as_slice(),[AdvanceTaskAction::RunPhase{mode,..}] if *mode == phase)
            );
        }
    }
}
