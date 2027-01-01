//! Structured phase diagnostics and eligibility for retained review recovery.
use super::model::Task;
/// A single performer-reported correction obstacle can be investigated in the
/// retained checkout. Never turn an independent gate into a source correction.
pub fn retained_fix_obstacle(task: &Task) -> bool {
    let rt = &task.task_runtime;
    retained_phase_precondition(task)
        && task.current_phase() == "fix"
        && rt.last_error_origin.as_deref() == Some("precondition")
        && rt.completion_kind.as_deref() == Some("precondition_unmet")
        && matches!(rt.unmet_preconditions.as_slice(), [reason] if !reason.trim().is_empty() && !decision_precondition(reason))
        && !rt
            .extra
            .contains_key(super::precondition_scope::OUT_OF_SCOPE_FIX_KEY)
        && !rt.extra.contains_key("decision_wait")
        && rt.resume_checks.is_empty()
        && rt.pid.is_none()
        && crate::supervisor::incident::repair_candidate(task)
}

pub fn unfinished_delivery(task: &Task) -> bool {
    task.task_runtime.last_error_code.as_deref() == Some("E902")
        && task.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
}

pub fn worker_patch_candidate(task: &Task) -> bool {
    let rt = &task.task_runtime;
    task.state == "blocked"
        && task.has_worktree_attached()
        && crate::supervisor::incident::repair_candidate(task)
        && rt.pid.is_none()
        && rt.resume_checks.is_empty()
        && !rt.extra.contains_key("decision_wait")
        && !rt.extra.contains_key("diagnostic_delivery")
        && rt.last_error_origin.as_deref() != Some("review_budget")
        && (retained_fix_obstacle(task)
            || (unfinished_delivery(task)
                && rt.unmet_preconditions.is_empty()
                && matches!(task.current_phase(), "dev" | "fix")))
}

/// Source and governance prerequisites resume the interrupted phase after
/// native checkpoint/worktree reconciliation, never a fresh implementation.
pub fn retained_phase_precondition(task: &Task) -> bool {
    task.state == "blocked"
        && task.has_worktree_attached()
        && task.task_runtime.last_error_code.as_deref() == Some("E903")
        && matches!(
            task.task_runtime.last_error_origin.as_deref(),
            Some("precondition" | "decisions" | "checkpoint_preflight")
        )
        && matches!(
            task.task_runtime.current_phase.as_deref(),
            Some("fix" | "test" | "testing" | "review" | "merge")
        )
}
pub fn compliance_block(task: &Task) -> Option<super::decisions::ReviewComplianceBlock> {
    if task.state != "blocked"
        || task.task_runtime.last_error_code.as_deref() != Some("E903")
        || task.task_runtime.last_error_origin.as_deref() != Some("decisions")
    {
        return None;
    }
    let block: super::decisions::ReviewComplianceBlock = serde_json::from_value(
        task.task_runtime
            .extra
            .get(super::decisions::COMPLIANCE_BLOCK_KEY)?
            .clone(),
    )
    .ok()?;
    let pin = task.task_runtime.extra.get("decision_context")?;
    (block.task_id == task.id
        && pin["phase"] == "review"
        && pin["attempt_id"] == block.attempt_id
        && pin["plan_id"] == block.plan_id
        && pin["digest"] == block.context_digest)
        .then_some(block)
}
pub fn decision_precondition(reason: &str) -> bool {
    [
        "DM_STALE:",
        "DM_COMPLIANCE:",
        "DM_EXTERNAL_VERIFICATION:",
        "DM_PENDING:",
    ]
    .iter()
    .any(|code| reason.contains(code))
}
pub fn effective_code(task: &Task) -> Option<&str> {
    task.task_runtime
        .last_error_code
        .as_deref()
        .filter(|v| !v.is_empty())
}
/// Internal refresh sentinels never identify an answerable native request.
pub fn decision_wait_id(task: &Task) -> Option<&str> {
    task.task_runtime
        .extra
        .get("decision_wait")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty() && *id != "context_refresh")
}
/// A decision left on a task by a previous phase cannot explain a newer fault.
pub(crate) fn blocked_decision_id(task: &Task) -> Option<&str> {
    let runtime = &task.task_runtime;
    if task.state != "blocked"
        || !matches!(runtime.last_error_code.as_deref(), None | Some("E903"))
        || !matches!(
            runtime.last_error_origin.as_deref(),
            None | Some("precondition" | "decisions")
        )
        || decision_integrity_block(task)
    {
        return None;
    }
    decision_wait_id(task)
}

pub(super) fn decision_integrity_block(task: &Task) -> bool {
    let runtime = &task.task_runtime;
    runtime.last_error_origin.as_deref() == Some("decision_context_refresh")
        || compliance_block(task).is_some()
        || runtime
            .extra
            .get("native_context_refresh")
            .and_then(|v| v.as_bool())
            == Some(true)
        || runtime
            .last_error_message
            .iter()
            .chain(&runtime.unmet_preconditions)
            .any(|reason| reason.contains("DM_COMPLIANCE:") || reason.contains("DM_STALE:"))
}
/// During context reconciliation the retained check describes a later step.
pub fn current_resume_checks(task: &Task) -> &[super::resume_check::CheckRef] {
    if context_refresh_blocked(task) {
        &[]
    } else {
        &task.task_runtime.resume_checks
    }
}
/// This includes legacy runner preconditions quoting native checkpoint errors.
/// Keep it distinct from strict decision-only refresh (different ownership checks).
pub fn checkpoint_drift(task: &Task) -> bool {
    let rt = &task.task_runtime;
    let mut messages = rt.last_error_message.iter().chain(&rt.unmet_preconditions);
    rt.last_error_code.as_deref() == Some("E903")
        && decision_wait_id(task).is_none()
        && !task.is_human_approval_gate()
        && messages.clone().all(|s| {
            !s.contains("DM_PENDING:")
                && !s.contains("DM_COMPLIANCE:")
                && !s.contains("DM_EXTERNAL_VERIFICATION:")
        })
        && messages.any(|s| s.contains(crate::session_store::checkpoints::recovery::CODE))
}
pub fn context_refresh_blocked(task: &Task) -> bool {
    decision_wait_id(task).is_none()
        && task.task_runtime.last_error_code.as_deref() == Some("E903")
        && matches!(
            task.task_runtime.last_error_origin.as_deref(),
            Some("decisions" | "decision_context_refresh")
        )
        && (task
            .task_runtime
            .extra
            .get("decision_wait")
            .and_then(serde_json::Value::as_str)
            == Some("context_refresh")
            || task
                .task_runtime
                .extra
                .get("native_context_refresh")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            || task
                .task_runtime
                .last_error_message
                .as_deref()
                .is_some_and(|s| s.contains("DM_STALE:")))
}
pub fn retained_review_protocol(task: &Task) -> bool {
    task.task_runtime.last_error_code.as_deref() == Some("E103")
        && task.task_runtime.last_error_origin.as_deref() == Some("output_protocol")
        && task.task_runtime.current_phase.as_deref() == Some("review")
        && task.task_runtime.pid.is_none()
        && task.has_worktree_attached()
}
/// Historical runners incorrectly converted this native fault into E906.
pub fn missing_result_protocol(task: &Task) -> bool {
    let runtime = &task.task_runtime;
    (runtime.last_error_code.as_deref() == Some("E103")
        && matches!(
            runtime.last_error_origin.as_deref(),
            Some("output_protocol" | "runner")
        )
        || runtime.last_error_code.as_deref() == Some("E906"))
        && [
            runtime.last_error.as_deref(),
            runtime.last_error_message.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|s| s.starts_with("Missing explicit MACC_TASK_RESULT;"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn free_text_cannot_replace_a_native_phase_error_code() {
        let mut task = Task::default();
        task.task_runtime.last_error=Some("Validation error: Decision control: Decision old-id has no passing independent compliance evidence".into());
        assert!(effective_code(&task).is_none());
        assert!(task.task_runtime.last_error_code.is_none());
        task.task_runtime.last_error = Some("build failed".into());
        assert!(effective_code(&task).is_none());
        task.task_runtime.last_error_code = Some("E903".into());
        assert_eq!(effective_code(&task), Some("E903"));
    }
}

pub fn retained_apply_failure(task: &Task) -> bool {
    let runtime = &task.task_runtime;
    let Some(record) = runtime.extra.get("dispatch_preparation_failure") else {
        return false;
    };
    task.state == "blocked"
        && runtime.current_phase.as_deref() == Some("dev")
        && runtime.last_error_origin.as_deref() == Some("dispatch_preparation")
        && record["phase"] == "dev"
        && runtime.claim_id.is_some()
        && record["claim_id"].as_str() == runtime.claim_id.as_deref()
        && (record["stage"] == "worktree_apply"
            || record["cause"].as_str().is_some_and(|cause| {
                cause.starts_with("Coordinator error [worktree_apply_failed]:")
            }))
}
