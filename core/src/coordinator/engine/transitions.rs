use super::fsm::{
    capture_last_assignment_before_clear, preserve_active_session_chain,
    store_classified_error_in_extra, BlockOutcome, JobCompletionResult, RetryOutcome,
};
use super::retry::RetryStrategy;
use crate::coordinator::error_normalizer::{
    E104_PERFORMER_PARTIAL_CHANGES, E105_PERFORMER_EXIT_NON_ZERO,
};
use crate::coordinator::model::Task;
use crate::coordinator::precondition_scope;
use crate::coordinator::rate_limit::{
    update_throttle_state, RateLimitInfo, ToolThrottleState, E601_RATE_LIMITED,
    E602_QUOTA_EXHAUSTED,
};
use crate::coordinator::{PerformerCompletionKind, RuntimeStatus, WorkflowState};

/// Error code for a failure the tool reported about itself.
fn tool_error_code(completion_kind: &PerformerCompletionKind) -> &'static str {
    match completion_kind {
        // The tool stopped after writing partial work.
        PerformerCompletionKind::ErrorWithChanges => E104_PERFORMER_PARTIAL_CHANGES,
        // The tool stopped without producing anything.
        _ => E105_PERFORMER_EXIT_NON_ZERO,
    }
}

/// Build the recorded failure text for a tool-reported error.
///
/// `reason` is the generic status line ("Tool execution failed with repository
/// changes."), which says *what* happened but never *why*. The tool's own
/// `MACC_TASK_RESULT_EXP` explanation is the only account of the cause, so it is
/// appended here — and when the tool omitted it, that omission is stated
/// explicitly rather than leaving a failure with no recorded reason.
fn describe_tool_error(task: &Task, reason: &str) -> String {
    match task
        .task_runtime
        .result_explanation
        .as_deref()
        .map(str::trim)
        .filter(|exp| !exp.is_empty())
    {
        Some(explanation) => format!("{} — {}", reason, explanation),
        None => format!(
            "{} (no explanation provided: the tool omitted the required MACC_TASK_RESULT_EXP line)",
            reason
        ),
    }
}

/// Build the operator-facing record for a task that stopped because its
/// preconditions are not satisfied (`precondition_unmet`, E903).
///
/// This is the text every client shows verbatim — the run's stop reason, the
/// TUI overlay, `macc status`, the web summary — so it must name the task, say
/// plainly that it *cannot be implemented yet* (this is not a malfunction), and
/// list each unmet condition. When the tool listed none, its explanation
/// stands in as the single condition rather than leaving the list empty.
pub fn describe_unmet_preconditions(
    task_id: &str,
    unmet: &[String],
    explanation: Option<&str>,
) -> String {
    let explanation = explanation.map(str::trim).filter(|value| {
        !crate::coordinator::result_protocol::missing_precondition_explanation(Some(value))
    });
    let items: Vec<&str> = if unmet.is_empty() {
        explanation.into_iter().collect()
    } else {
        unmet.iter().map(String::as_str).collect()
    };
    let mut out = format!(
        "Task {} cannot be implemented because the following precondition{} not satisfied:",
        task_id,
        if items.len() == 1 { " is" } else { "s are" }
    );
    if items.is_empty() {
        out.push_str(
            "
  - (the tool did not name the condition: MACC_TASK_PRECONDITION and MACC_TASK_RESULT_EXP were both missing)",
        );
    }
    for item in &items {
        out.push_str(
            "
  - ",
        );
        out.push_str(item);
    }
    if !unmet.is_empty() {
        if let Some(explanation) = explanation {
            out.push_str(
                "
Tool summary: ",
            );
            out.push_str(explanation);
        }
    }
    out
}

/// Whether `strategy` records a provider availability failure (rate limit or
/// quota), the only outcomes that own the task's `throttle_state`.
fn is_availability_outcome(strategy: &RetryStrategy) -> bool {
    matches!(
        strategy,
        RetryStrategy::Retry {
            outcome: RetryOutcome::RateLimitBackoff { .. }
                | RetryOutcome::QuotaExhaustedRequeue { .. },
            ..
        }
    )
}

/// Drop the throttle bookkeeping a previous rate-limit or quota outcome left on
/// the task. Any other outcome means the tool ran and answered, so a stale
/// `throttled_until` (a quota cooldown can be a day) must not survive into
/// later decisions; the delay it imposed on the task goes with it.
fn clear_stale_throttle(task: &mut Task) {
    let runtime = task.ensure_runtime();
    if runtime.extra.remove("throttle_state").is_some() {
        runtime.delayed_until = None;
    }
}

pub(super) fn apply_state_transitions(
    task: &mut Task,
    strategy: &RetryStrategy,
    now: &str,
) -> JobCompletionResult {
    if !is_availability_outcome(strategy) {
        clear_stale_throttle(task);
    }
    if matches!(
        strategy,
        RetryStrategy::PhaseDone { .. } | RetryStrategy::Merge { .. }
    ) {
        task.task_runtime
            .extra
            .remove(crate::coordinator::repair_handoff::CANDIDATE_KEY);
    }
    match strategy {
        RetryStrategy::Retry {
            same_worktree,
            reason,
            outcome,
        } => match outcome {
            RetryOutcome::ToolReportedError {
                completion_kind,
                tool_error,
            } => {
                let detail = describe_tool_error(task, reason);
                task.set_workflow_state(WorkflowState::Todo);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                if !same_worktree {
                    task.worktree = None;
                }
                let runtime = task.ensure_runtime();
                // Tool-reported errors are re-dispatched as new runner
                // invocations. Count every re-dispatch so failures without
                // changes cannot bypass the retry budget indefinitely.
                runtime.increment_retries();
                runtime.completion_kind = Some(completion_kind.as_str().to_string());
                runtime.set_status(RuntimeStatus::Failed);
                runtime.current_phase = None;
                runtime.pid = None;
                // Record the reason in the *typed* error fields, not only in
                // `last_error`. `result_explanation` lives in the runtime's
                // serialized payload, which later writes can overwrite, so the
                // tool's stated reason for stopping was routinely lost -- a task
                // could fail with nothing but a generic "Tool execution failed"
                // on record. `last_error_message` is a first-class storage
                // column and survives.
                runtime.set_last_error_details(
                    tool_error_code(completion_kind),
                    "tool",
                    detail.clone(),
                );
                runtime.last_error = Some(detail.clone());
                task.tool = None;
                task.assignee = None;
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: completion_kind.as_str(),
                    detail,
                    completion_kind: Some(*completion_kind),
                    tool_error: tool_error.clone(),
                }
            }
            RetryOutcome::AttemptRetry {
                error,
                tool_error,
                now_ts,
            } => {
                task.set_workflow_state(WorkflowState::Claimed);
                let runtime = task.ensure_runtime();
                runtime.set_status(RuntimeStatus::Running);
                runtime.current_phase = Some("dev".to_string());
                runtime.completion_kind = None;
                runtime.pid = None;
                runtime.set_last_error_details(
                    error.code.clone(),
                    error.origin.clone(),
                    error.message.clone(),
                );
                runtime.last_error = Some(reason.clone());
                store_classified_error_in_extra(runtime, tool_error, *now_ts);
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: true,
                    status_label: "retry",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: tool_error.clone(),
                }
            }
            RetryOutcome::RateLimitBackoff {
                backoff,
                delayed_until,
                error,
                tool_error,
                now_ts,
            } => {
                let tool_id_str = task.tool.as_deref().unwrap_or("").to_string();
                let runtime = task.ensure_runtime();
                let mut throttle: ToolThrottleState = runtime
                    .extra
                    .get("throttle_state")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_else(|| ToolThrottleState {
                        tool_id: tool_id_str.clone(),
                        ..Default::default()
                    });
                let rli = RateLimitInfo {
                    tool_id: tool_id_str,
                    error_code: E601_RATE_LIMITED.to_string(),
                    retry_after_seconds: tool_error.as_ref().and_then(|te| te.retry_after_seconds),
                    detected_at: *now_ts,
                    source_header: None,
                };
                update_throttle_state(&mut throttle, &rli, *backoff, *now_ts);
                if let Ok(v) = serde_json::to_value(&throttle) {
                    runtime.extra.insert("throttle_state".to_string(), v);
                }
                // Tool cooldown is persisted independently. An attached task
                // can immediately continue with another available tool.
                runtime.delayed_until = if *same_worktree {
                    None
                } else {
                    Some(delayed_until.clone())
                };
                runtime.set_status(RuntimeStatus::Idle);
                runtime.current_phase = Some("dev".to_string());
                runtime.completion_kind = None;
                runtime.pid = None;
                runtime.set_last_error_details(
                    error.code.clone(),
                    error.origin.clone(),
                    error.message.clone(),
                );
                runtime.last_error = Some(format!("rate-limited; backoff {}s", backoff));
                store_classified_error_in_extra(runtime, tool_error, *now_ts);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                if *same_worktree {
                    task.ensure_runtime().set_status(RuntimeStatus::Failed);
                } else {
                    task.worktree = None;
                }
                task.set_workflow_state(WorkflowState::Todo);
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "rate_limit_backoff",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: tool_error.clone(),
                }
            }
            RetryOutcome::QuotaExhaustedRequeue {
                cooldown,
                error,
                tool_error,
                now_ts,
            } => {
                let tool_id_str = crate::coordinator::quota_scope::assignment(
                    task,
                    task.tool.as_deref().unwrap_or(""),
                );
                let runtime = task.ensure_runtime();
                let mut throttle: ToolThrottleState = runtime
                    .extra
                    .get("throttle_state")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_else(|| ToolThrottleState {
                        tool_id: tool_id_str.clone(),
                        ..Default::default()
                    });
                let rli = RateLimitInfo {
                    tool_id: tool_id_str,
                    error_code: E602_QUOTA_EXHAUSTED.to_string(),
                    retry_after_seconds: Some(*cooldown),
                    detected_at: *now_ts,
                    source_header: None,
                };
                update_throttle_state(&mut throttle, &rli, *cooldown, *now_ts);
                if let Ok(v) = serde_json::to_value(&throttle) {
                    runtime.extra.insert("throttle_state".to_string(), v);
                }
                runtime.set_status(RuntimeStatus::Idle);
                runtime.completion_kind = None;
                runtime.pid = None;
                runtime.set_last_error_details(
                    error.code.clone(),
                    error.origin.clone(),
                    format!(
                        "Tool unavailable due to quota exhaustion (E602); cooldown {}s",
                        cooldown
                    ),
                );
                runtime.last_error = Some(format!("quota exhausted; cooldown {}s", cooldown));
                // Availability belongs to the tool; another tool can run the task now.
                runtime.delayed_until = None;
                if *same_worktree {
                    runtime.set_status(RuntimeStatus::Failed);
                }
                store_classified_error_in_extra(runtime, tool_error, *now_ts);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                if !same_worktree {
                    task.worktree = None;
                }
                task.set_workflow_state(WorkflowState::Todo);
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "quota_exhausted_requeue",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: tool_error.clone(),
                }
            }
            RetryOutcome::AutoRetry {
                error,
                tool_error,
                now_ts,
            } => {
                task.set_workflow_state(WorkflowState::Todo);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                if !same_worktree {
                    task.worktree = None;
                }
                let runtime = task.ensure_runtime();
                runtime.increment_retries();
                runtime.set_status(if *same_worktree {
                    RuntimeStatus::Failed
                } else {
                    RuntimeStatus::Idle
                });
                runtime.pid = None;
                runtime.current_phase = Some("dev".to_string());
                runtime.completion_kind = None;
                runtime.set_last_error_details(
                    error.code.clone(),
                    error.origin.clone(),
                    error.message.clone(),
                );
                runtime.last_error = Some(reason.clone());
                store_classified_error_in_extra(runtime, tool_error, *now_ts);
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "auto_retry",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: tool_error.clone(),
                }
            }
        },
        RetryStrategy::Block { reason, outcome } => match outcome {
            BlockOutcome::InvalidInput => {
                task.set_workflow_state(WorkflowState::Blocked);
                let runtime = task.ensure_runtime();
                runtime.set_status(RuntimeStatus::Failed);
                runtime.pid = None;
                runtime.set_last_error_details("E901", "coordinator", reason.clone());
                runtime.last_error = Some(reason.clone());
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "failed",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: None,
                }
            }
            BlockOutcome::TerminalFailure {
                error,
                tool_error,
                now_ts,
            } => {
                task.set_workflow_state(WorkflowState::Blocked);
                let runtime = task.ensure_runtime();
                runtime.set_status(RuntimeStatus::Failed);
                runtime.completion_kind = None;
                runtime.pid = None;
                runtime.set_last_error_details(
                    error.code.clone(),
                    error.origin.clone(),
                    error.message.clone(),
                );
                runtime.last_error = Some(reason.clone());
                store_classified_error_in_extra(runtime, tool_error.as_ref(), *now_ts);
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "failed",
                    detail: reason.clone(),
                    completion_kind: None,
                    tool_error: tool_error.as_ref().clone(),
                }
            }
            BlockOutcome::RetryBudgetExhausted {
                completion_kind,
                tool_error,
                attempts,
            } => {
                // Preserve committed work for error-with-changes so the operator
                // can recover it. A failure without changes has no worktree state
                // worth retaining.
                // Carry the tool's own explanation into the blocked record too:
                // it is the operator's only account of why the task kept failing.
                let described = describe_tool_error(task, reason);
                task.set_workflow_state(WorkflowState::Blocked);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                let branch = task.branch().unwrap_or_default().to_string();
                if *completion_kind == PerformerCompletionKind::ErrorWithoutChanges {
                    task.worktree = None;
                }
                let runtime = task.ensure_runtime();
                runtime.completion_kind = Some(completion_kind.as_str().to_string());
                runtime.set_status(RuntimeStatus::Failed);
                runtime.current_phase = None;
                runtime.pid = None;
                let detail = if *completion_kind == PerformerCompletionKind::ErrorWithoutChanges {
                    format!(
                        "{} (retry budget exhausted after {} attempt(s))",
                        described, attempts
                    )
                } else if branch.is_empty() {
                    format!(
                        "{} (retry budget exhausted after {} attempt(s) in the same worktree)",
                        described, attempts
                    )
                } else {
                    format!(
                        "{} (retry budget exhausted after {} attempt(s); work is retained on branch {})",
                        described, attempts, branch
                    )
                };
                runtime.set_last_error_details("E902", "coordinator", detail.clone());
                runtime.last_error = Some(detail.clone());
                task.tool = None;
                task.assignee = None;
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: "retry_budget_exhausted",
                    detail,
                    completion_kind: Some(*completion_kind),
                    tool_error: tool_error.as_ref().clone(),
                }
            }
            BlockOutcome::ToolReportedTerminal {
                preflight,
                completion_kind,
                error_code,
                attempts,
            } => {
                if *completion_kind == PerformerCompletionKind::PreconditionUnmet
                    && task
                        .task_runtime
                        .extra
                        .get("native_context_refresh")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                {
                    task.set_workflow_state(WorkflowState::Blocked);
                    preserve_active_session_chain(task);
                    let runtime = task.ensure_runtime();
                    runtime.pid = None;
                    runtime.set_status(RuntimeStatus::Idle);
                    runtime
                        .extra
                        .insert("decision_wait".into(), serde_json::json!("context_refresh"));
                    runtime.set_last_error_details("E903","decision_context_refresh","DM_STALE: native context refresh required; retained phase and worktree preserved");
                    task.touch_state_changed(now);
                    // Resumption goes through decision sync, never retry salvage/merge.
                    return JobCompletionResult {
                        should_retry: false,
                        status_label: "context_refresh",
                        detail: "Native decision context changed; refreshing the retained phase"
                            .into(),
                        completion_kind: Some(*completion_kind),
                        tool_error: None,
                    };
                }
                // A precondition stop is a correct outcome, not a tool error:
                // record it as "cannot be implemented because …" with the
                // conditions listed, never as "tool execution failed".
                let mut out_of_scope = Vec::new();
                let detail = if *completion_kind == PerformerCompletionKind::PreconditionUnmet {
                    let mut texts: Vec<&str> = task
                        .task_runtime
                        .unmet_preconditions
                        .iter()
                        .map(String::as_str)
                        .collect();
                    texts.extend(task.task_runtime.result_explanation.as_deref());
                    out_of_scope = precondition_scope::out_of_scope_paths(task, &texts);
                    let mut detail = describe_unmet_preconditions(
                        &task.id,
                        &task.task_runtime.unmet_preconditions,
                        task.task_runtime.result_explanation.as_deref(),
                    );
                    if !out_of_scope.is_empty() {
                        detail.push('\n');
                        detail.push_str(&precondition_scope::out_of_scope_note(
                            &task.id,
                            &out_of_scope,
                        ));
                    }
                    detail
                } else {
                    let described = describe_tool_error(task, reason);
                    let suffix = if *error_code == "E907" {
                        format!(
                            "identical explanation repeated on {} consecutive attempts",
                            attempts
                        )
                    } else {
                        "explained failure without repository changes; not retried".to_string()
                    };
                    format!("{} ({})", described, suffix)
                };
                let origin = if *preflight {
                    "checkpoint_preflight"
                } else if *completion_kind == PerformerCompletionKind::PreconditionUnmet {
                    "precondition"
                } else {
                    "coordinator"
                };
                task.set_workflow_state(WorkflowState::Blocked);
                preserve_active_session_chain(task);
                capture_last_assignment_before_clear(task);
                if !preflight && *completion_kind != PerformerCompletionKind::ErrorWithChanges {
                    task.worktree = None;
                }
                let runtime = task.ensure_runtime();
                runtime.completion_kind = Some(completion_kind.as_str().to_string());
                runtime.set_status(RuntimeStatus::Failed);
                runtime.current_phase = preflight.then(|| "dev".into());
                runtime.pid = None;
                runtime.set_last_error_details(*error_code, origin, detail.clone());
                runtime.last_error = Some(detail.clone());
                if out_of_scope.is_empty() {
                    runtime
                        .extra
                        .remove(precondition_scope::OUT_OF_SCOPE_FIX_KEY);
                } else {
                    runtime.extra.insert(
                        precondition_scope::OUT_OF_SCOPE_FIX_KEY.to_string(),
                        serde_json::json!({ "paths": out_of_scope }),
                    );
                }
                task.tool = None;
                task.assignee = None;
                task.touch_state_changed(now);
                JobCompletionResult {
                    should_retry: false,
                    status_label: completion_kind.as_str(),
                    detail,
                    completion_kind: Some(*completion_kind),
                    tool_error: None,
                }
            }
        },
        RetryStrategy::Merge {
            detail,
            completion_kind,
            tool_error,
        } => {
            task.set_workflow_state(WorkflowState::Merged);
            let runtime = task.ensure_runtime();
            super::phase_failure::clear(runtime);
            runtime.completion_kind = Some(completion_kind.as_str().to_string());
            runtime.set_status(RuntimeStatus::Idle);
            runtime.current_phase = None;
            runtime.pid = None;
            task.touch_state_changed(now);
            JobCompletionResult {
                should_retry: false,
                status_label: match completion_kind {
                    PerformerCompletionKind::AlreadySatisfied => "already_satisfied",
                    PerformerCompletionKind::SuccessWithoutChanges => "success_without_changes",
                    _ => "already_satisfied",
                },
                detail: detail.clone(),
                completion_kind: Some(*completion_kind),
                tool_error: tool_error.clone(),
            }
        }
        RetryStrategy::PhaseDone {
            detail,
            completion_kind,
        } => {
            task.set_workflow_state(WorkflowState::InProgress);
            let runtime = task.ensure_runtime();
            super::phase_failure::clear(runtime);
            runtime.completion_kind = Some(completion_kind.as_str().to_string());
            runtime.set_status(RuntimeStatus::PhaseDone);
            runtime.current_phase = Some("dev".to_string());
            runtime.pid = None;
            task.touch_state_changed(now);
            JobCompletionResult {
                should_retry: false,
                status_label: "phase_done",
                detail: detail.clone(),
                completion_kind: Some(*completion_kind),
                tool_error: None,
            }
        }
        RetryStrategy::NoOp => JobCompletionResult {
            should_retry: false,
            status_label: "failed",
            detail: "completion strategy resolved to no-op".to_string(),
            completion_kind: None,
            tool_error: None,
        },
    }
}

#[cfg(test)]
mod describe_unmet_preconditions_tests {
    use super::describe_unmet_preconditions;

    #[test]
    fn lists_every_condition_and_names_the_task() {
        let unmet = vec![
            "SEC-CR-001 is still pending Product Owner approval".to_string(),
            "Recovery-code persistence has no database entity".to_string(),
        ];
        let text = describe_unmet_preconditions(
            "SEC-API-003",
            &unmet,
            Some("Required decisions unresolved."),
        );
        assert!(text.starts_with(
            "Task SEC-API-003 cannot be implemented because the following preconditions are not satisfied:"
        ), "{text}");
        assert!(text.contains("\n  - SEC-CR-001 is still pending Product Owner approval"));
        assert!(text.contains("\n  - Recovery-code persistence has no database entity"));
        assert!(text.contains("\nTool summary: Required decisions unresolved."));
        assert!(!text.to_ascii_lowercase().contains("tool execution failed"));
    }

    #[test]
    fn single_condition_uses_singular_wording() {
        let unmet = vec!["the observation window has not run".to_string()];
        let text = describe_unmet_preconditions("T-1", &unmet, None);
        assert!(
            text.contains("the following precondition is not satisfied:"),
            "{text}"
        );
        assert!(text.contains("\n  - the observation window has not run"));
        assert!(!text.contains("Tool summary"));
    }

    #[test]
    fn explanation_stands_in_when_no_condition_was_listed() {
        // Older tools (or a tool that ignored the contract) emit only the
        // one-line explanation; it must still surface as the condition.
        let text = describe_unmet_preconditions("T-1", &[], Some("acceptance verdict is rejected"));
        assert!(text.contains("precondition is not satisfied:"), "{text}");
        assert!(text.contains("\n  - acceptance verdict is rejected"));
    }

    #[test]
    fn total_silence_is_stated_not_hidden() {
        let text = describe_unmet_preconditions("T-1", &[], None);
        assert!(
            text.contains("the tool did not name the condition"),
            "{text}"
        );
    }
}

#[cfg(test)]
mod quota_scope_tests {
    use super::*;
    #[test]
    fn quota_cooldown_uses_the_captured_pool_and_retains_attached_work() {
        let mut task: Task=serde_json::from_value(serde_json::json!({"id":"Q","state":"in_progress","tool":"test-tool","worktree":{"worktree_path":"worker-kept","branch":"ai/task-kept","base_branch":"main"},"task_runtime":{"status":"running","current_phase":"dev","quota_scope_key":"test-tool::pool-a"}})).unwrap();
        task.task_runtime
            .extra
            .insert("quota_scope_key".into(), "test-tool::pool-a".into());
        let result = apply_state_transitions(
            &mut task,
            &RetryStrategy::Retry {
                same_worktree: true,
                reason: "quota".into(),
                outcome: RetryOutcome::QuotaExhaustedRequeue {
                    cooldown: 231527,
                    now_ts: 100,
                    error: super::super::fsm::CompletionErrorDetails {
                        code: "E602".into(),
                        origin: "tool".into(),
                        message: "quota".into(),
                    },
                    tool_error: None,
                },
            },
            "2026-10-21T00:00:00Z",
        );
        assert_eq!(result.status_label, "quota_exhausted_requeue");
        assert_eq!(task.worktree_path(), Some("worker-kept"));
        let throttle: ToolThrottleState =
            serde_json::from_value(task.task_runtime.extra["throttle_state"].clone()).unwrap();
        assert_eq!(throttle.tool_id, "test-tool::pool-a");
        assert_eq!(throttle.throttled_until, 231627);
        assert!(task.task_runtime.delayed_until.is_none());
    }
}

#[cfg(test)]
mod context_refresh_tests {
    use super::*;
    #[test]
    fn native_refresh_preserves_phase_and_assignment_without_entering_salvage() {
        let mut task:Task=serde_json::from_value(serde_json::json!({"id":"A","state":"in_progress","tool":"codex","assignee":"worker-01","worktree":{"worktree_path":"/tmp/retained","branch":"ai/A"},"task_runtime":{"current_phase":"fix","native_context_refresh":true}})).unwrap();
        let before = task.worktree.clone();
        let result = apply_state_transitions(
            &mut task,
            &RetryStrategy::Block {
                reason: "native context changed".into(),
                outcome: BlockOutcome::ToolReportedTerminal {
                    preflight: false,
                    completion_kind: PerformerCompletionKind::PreconditionUnmet,
                    error_code: "E903",
                    attempts: 1,
                },
            },
            "2026-11-14T12:00:00Z",
        );
        assert_eq!(result.status_label, "context_refresh");
        assert!(
            !result.should_retry,
            "generic retries can salvage and merge; refresh must use native sync"
        );
        assert_eq!(task.worktree, before);
        assert_eq!(task.tool.as_deref(), Some("codex"));
        assert_eq!(task.task_runtime.current_phase.as_deref(), Some("fix"));
        assert_eq!(task.task_runtime.extra["decision_wait"], "context_refresh");
    }
}
