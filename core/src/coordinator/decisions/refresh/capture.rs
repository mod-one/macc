//! Upgrade recovery for registries that charged capture contention as drift.
use super::{recovery, waiting, Path, Stage, Task, LIMIT, STAGES};
use crate::session_store::checkpoints;

/// Called only for an exhausted stage with a matching saved fingerprint and
/// plan revision. A diagnostic can authorize a new check, never a dispatch.
pub(super) fn reopen(root: &Path, task: &mut Task, stage: Stage) -> bool {
    let rt = &task.task_runtime;
    if stage == Stage::Decision
        || task.state != "blocked"
        || task.is_human_approval_gate()
        || task.blocked_on_external.is_some()
        || rt.pid.is_some()
        || rt.last_error_code.as_deref() != Some("E903")
        || rt.last_error_origin.as_deref() != Some("decision_context_refresh")
        || rt.extra.get("decision_wait").and_then(|v| v.as_str()) != Some("context_refresh")
    {
        return false;
    }
    // The old diagnostic was per task, not per stage. Never guess which
    // counter it belonged to if more than one stage is exhausted.
    if STAGES.into_iter().any(|other| {
        other != stage
            && rt
                .extra
                .get(other.keys().0)
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                >= LIMIT
    }) {
        return false;
    }
    let old = format!(
        "DM_STALE: native context reconciliation blocked: {}",
        checkpoints::legacy_capture_error()
    );
    if rt.last_error_message.as_ref() != Some(&old)
        || rt.last_error.as_ref() != Some(&old)
        || rt.unmet_preconditions.as_slice() != std::slice::from_ref(&old)
        || !matches!(recovery::has_task_checkpoint(root, &task.id), Ok(true))
    {
        return false;
    }
    match recovery::preview_decision_context(root, &task.id) {
        Ok(()) => true,
        Err(review @ crate::MaccError::CheckpointWorktreeReview { .. }) => {
            // Surface the actual review requirement and stop rescanning an
            // unchanged conflict on every sync. Keep the exhausted counter.
            waiting::record_refresh_failure(task, &review);
            false
        }
        Err(_) => false,
    }
}
