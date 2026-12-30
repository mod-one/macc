//! Operator retry is a new dispatch only when there is no retained attempt.
use super::{
    model::{Task, TaskRegistry},
    review_budget, task_selector, worker_activity, RuntimeStatus, WorkflowState,
};
use crate::{MaccError, Result};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Fresh,
    Development,
    Correction,
    Test,
    Review,
}

impl Retry {
    /// Static eligibility for the registry inspector. The writer also checks
    /// the task revision, decision owner and worker activity before applying.
    pub fn plan(task: &Task, limit: Option<usize>) -> Result<Self> {
        task.require_released()?;
        let rt = &task.task_runtime;
        let refuse =
            |reason: &str| MaccError::Validation(format!("Cannot retry {}: {reason}", task.id));
        if task.workflow_state() != Some(WorkflowState::Blocked) || task.is_human_approval_gate() {
            return Err(refuse("select a blocked failure"));
        }
        crate::session_store::checkpoints::recovery::guard_fresh_retry(task)?;
        let budget = rt.last_error_origin.as_deref() == Some("review_budget");
        if budget {
            review_budget::ensure_resume_available(task, limit)?;
        }
        if task.runtime_status() != RuntimeStatus::Failed {
            return Err(refuse(if budget {
                "resume the coordinator to reconsider the review limit"
            } else {
                "the recorded attempt is not failed"
            }));
        }
        if task.blocked_on_external.is_some() && !task.external_block_is_cleared()
            || rt.extra.contains_key("decision_wait")
            || !rt.unmet_preconditions.is_empty()
            || rt.merge_result_pending == Some(true)
            || rt.reserved_review_attempts() != 0
            || matches!(
                rt.last_error_code.as_deref(),
                Some("E903" | "E905" | "E910")
            )
        {
            return Err(refuse(
                "resolve the recorded hold through coordinator recovery first",
            ));
        }
        let phase = task.current_phase();
        if (budget && !matches!(phase, "fix" | "review"))
            || (rt.test_requested() && !matches!(phase, "test" | "testing"))
            || (phase != "fix"
                && (rt.correction_pending()
                    || rt.extra.contains_key("compliance_correction_pending")))
        {
            return Err(refuse("the recorded phase does not match the pending work"));
        }
        if !task.has_worktree_attached()
            && phase == "dev"
            && rt.completion_kind.as_deref() != Some("error_with_changes")
            && rt.claim_id.is_none()
            && rt.reviews_used() == 0
            && !rt.test_requested()
        {
            return Ok(Self::Fresh);
        }
        if [task.branch(), task.worktree_path(), rt.claim_id.as_deref()]
            .iter()
            .any(|value| value.is_none_or(|v| v.trim().is_empty()))
        {
            return Err(refuse(
                "incomplete worker binding. Reconcile the retained assignment first",
            ));
        }
        match phase {
            "dev" if rt.current_phase.is_some() || rt.reviews_used() == 0 => Ok(Self::Development),
            "fix" => {
                review_budget::ensure_resume_available(task, limit)?;
                Ok(Self::Correction)
            }
            "test" | "testing" => Ok(Self::Test),
            "review" => {
                review_budget::ensure_review_available(task, limit)?;
                Ok(Self::Review)
            }
            _ => Err(refuse(
                "inspect the retained phase before resuming the coordinator",
            )),
        }
    }

    pub(crate) fn checked(
        root: &Path,
        registry: &TaskRegistry,
        task: &Task,
        limit: Option<usize>,
    ) -> Result<Self> {
        let plan = Self::plan(task, limit)?;
        let satisfied = task_selector::effective_dependency_ids(
            registry,
            registry.external_merged_task_ids.iter(),
        );
        if task.dependencies.iter().any(|id| !satisfied.contains(id)) {
            return Err(MaccError::Validation(format!(
                "Resolve dependencies of {} before retrying.",
                task.id
            )));
        }
        worker_activity::ensure_available(root, registry, task)?;
        if let Some(wait) = super::decisions::pending_for_task(root, &task.id)? {
            return Err(MaccError::Validation(wait.reason()));
        }
        Ok(plan)
    }

    pub(crate) fn apply(self, task: &mut Task, limit: Option<usize>, now: &str) -> Result<()> {
        match self {
            Self::Fresh => {
                task.clear_failed_assignment();
                task.set_workflow_state(WorkflowState::Todo);
            }
            Self::Development => {
                // Failed + todo with the worker attached is the selector's
                // same-worktree retry. Keep the claim and failure evidence.
                task.set_workflow_state(WorkflowState::Todo);
            }
            Self::Correction => {
                if task.task_runtime.last_error_origin.as_deref() == Some("review_budget") {
                    review_budget::reconsider(task, limit, now);
                    if task.workflow_state() != Some(WorkflowState::ChangesRequested) {
                        return Err(MaccError::Validation("Correction remains held. Resume the coordinator after resolving the hold.".into()));
                    }
                } else {
                    task.set_workflow_state(WorkflowState::ChangesRequested);
                }
            }
            Self::Test => {
                task.task_runtime.request_test();
                task.set_workflow_state(WorkflowState::InProgress);
            }
            Self::Review => {
                task.task_runtime
                    .extra
                    .entry("review_refresh_required".to_owned())
                    .or_insert_with(|| serde_json::json!("Retry retained review"));
                task.set_workflow_state(WorkflowState::Testing);
            }
        }
        task.task_runtime.delayed_until = None;
        task.touch_state_changed(now);
        Ok(())
    }
}

impl Task {
    /// Only explicit abandonment or a fresh dispatch may discard this binding.
    pub(crate) fn clear_failed_assignment(&mut self) {
        self.clear_assignment();
        let runtime = self.ensure_runtime();
        runtime.set_status(RuntimeStatus::Idle);
        runtime.pid = None;
        runtime.current_phase = None;
        runtime.last_error = None;
        runtime.clear_last_error_details();
        runtime.last_heartbeat = None;
        runtime.clear_attempt_start();
        runtime.attempt = None;
        runtime.completion_kind = None;
        runtime.merge_result_pending = Some(false);
        runtime.merge_result_file = None;
        runtime.merge_worker_pid = None;
        runtime.merge_result_started_at = None;
        runtime.delayed_until = None;
    }
}
