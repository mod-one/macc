//! Interactive decisions are bound to one task, never to the age of a list page.
use super::{edit_registry_at, CoordinatorReader, MaccError, Result, Task, TaskRegistry};
use crate::coordinator::{
    control, review_budget, task_selector, worker_activity, RuntimeStatus, WorkflowState,
};
use crate::session_store::checkpoints::recovery;

pub const STALE: &str = "registry_task_conflict";
pub const MISSING: &str = "registry_task_missing";

fn conflict(message: impl Into<String>) -> MaccError {
    MaccError::Coordinator {
        code: STALE,
        message: message.into(),
    }
}

/// Heartbeats are overlaid from telemetry on reads. They do not change the
/// assignment or the failure that the operator inspected.
pub fn revision(task: &Task) -> Result<String> {
    let mut durable = task.clone();
    durable.task_runtime.last_heartbeat = None;
    control::task_revision(&durable)
}

pub enum Action {
    Requeue,
    Reassign(String),
    Abandon,
    Testing,
    Review { limit: Option<usize> },
}

impl Action {
    fn apply(self, task: &mut Task, now: &str) -> Result<()> {
        let state = task.workflow_state();
        let status = task.runtime_status();
        if task.is_merged()
            || task.is_human_approval_gate()
            || matches!(
                state,
                None | Some(WorkflowState::Abandoned | WorkflowState::Approved)
            )
            || matches!(status, RuntimeStatus::Running | RuntimeStatus::Dispatched)
            || worker_activity::process_active(task)?
        {
            return Err(conflict(format!(
                "Task {} cannot be changed in state {} with runtime {}",
                task.id,
                task.state,
                status.as_str()
            )));
        }
        match self {
            Self::Requeue => {
                recovery::guard_fresh_retry(task)?;
                if state != Some(WorkflowState::Blocked)
                    && !matches!(
                        status,
                        RuntimeStatus::Failed | RuntimeStatus::Stale | RuntimeStatus::Paused
                    )
                {
                    return Err(conflict(format!(
                        "Task {} cannot be requeued from state {}",
                        task.id, task.state
                    )));
                }
                task.set_workflow_state(WorkflowState::Todo);
            }
            Self::Abandon => task.set_workflow_state(WorkflowState::Abandoned),
            Self::Reassign(tool) => {
                if task.is_active() {
                    return Err(conflict(format!("Task {} is active", task.id)));
                }
                if tool.trim().is_empty() {
                    return Err(MaccError::Validation(
                        "reassign action requires a non-empty tool".into(),
                    ));
                }
                if task.task_runtime.completion_kind.as_deref() != Some("error_with_changes")
                    && !recovery::prelaunch_block(task)
                {
                    task.clear_assignment();
                }
                task.tool = Some(tool.trim().to_owned());
                task.updated_at = Some(now.into());
                return Ok(());
            }
            Self::Review { limit } => {
                review_budget::ensure_review_available(task, limit)
                    .map_err(|e| conflict(e.to_string()))?;
                task.set_workflow_state(WorkflowState::Reviewing);
                task.task_runtime.extra.insert(
                    "review_refresh_required".into(),
                    serde_json::json!("Operator requested review"),
                );
            }
            Self::Testing => task.set_workflow_state(WorkflowState::Testing),
        }
        task.touch_state_changed(now);
        let phase = match task.workflow_state() {
            Some(WorkflowState::Testing) => Some("test"),
            Some(WorkflowState::Reviewing) => Some("review"),
            _ => {
                task.clear_assignment();
                None
            }
        };
        let runtime = task.ensure_runtime();
        runtime.set_status(RuntimeStatus::Idle);
        runtime.pid = None;
        runtime.current_phase = phase.map(str::to_owned);
        runtime.last_error = None;
        runtime.clear_last_error_details();
        runtime.last_heartbeat = None;
        runtime.clear_attempt_start();
        if phase.is_none() {
            runtime.attempt = None;
            runtime.completion_kind = None;
            runtime.merge_result_pending = Some(false);
            runtime.merge_result_file = None;
            runtime.merge_worker_pid = None;
            runtime.merge_result_started_at = None;
            runtime.delayed_until = None;
        }
        Ok(())
    }
}

/// Check the exact task observed by the caller under the writer lock.
pub fn edit_task(
    reader: &CoordinatorReader,
    id: &str,
    expected: &str,
    action: Action,
) -> Result<Task> {
    edit_registry_at(reader.sqlite.paths.clone(), reader.mode, |registry| {
        let index = registry
            .tasks
            .iter()
            .position(|t| t.id == id)
            .ok_or_else(|| MaccError::Coordinator {
                code: MISSING,
                message: format!("Unknown task {id}"),
            })?;
        if registry.tasks[index + 1..].iter().any(|t| t.id == id) {
            return Err(conflict(format!("Ambiguous task {id}")));
        }
        let task = &registry.tasks[index];
        if revision(task)? != expected {
            return Err(conflict(format!(
                "Task {id} changed. Refresh the task and review the current state before retrying."
            )));
        }
        if matches!(action, Action::Testing | Action::Review { .. }) {
            if let Some((resource, lock)) = registry.conflicting_locks(task).next() {
                return Err(conflict(lock.describe(resource)));
            }
        }
        let now = chrono::Utc::now().to_rfc3339();
        action.apply(&mut registry.tasks[index], &now)?;
        reconcile(registry, id, &now)?;
        Ok(registry.tasks[index].clone())
    })
}

// Full coordinator snapshots can have been prepared *before* an operator
// commit. Keep a per-task fence outside the PRD and worker context. A parked
// PRD with a different set of task IDs can still replace the active registry.
const EDITS: &str = "operator_revisions";

pub(super) fn check_snapshot(current: &serde_json::Value, next: &TaskRegistry) -> Result<()> {
    let Some(edits) = current.get(EDITS).and_then(serde_json::Value::as_object) else {
        return Ok(());
    };
    for task in &next.tasks {
        if let Some(expected) = edits.get(&task.id) {
            if next.extra.get(EDITS).and_then(|v| v.get(&task.id)) != Some(expected) {
                return Err(conflict(format!(
                    "Task {} changed during coordinator publication. Reload the registry before retrying.", task.id
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn reconcile(registry: &mut TaskRegistry, id: &str, now: &str) -> Result<()> {
    let edits = registry
        .extra
        .entry(EDITS.to_owned())
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| conflict("Invalid operator revision metadata"))?;
    edits.insert(id.to_owned(), serde_json::json!(uuid::Uuid::new_v4()));
    task_selector::reconcile_after_edit(registry, id, now);
    let previous = registry.resource_locks.clone();
    registry.recompute_resource_locks(now);
    // Preserve independent owners, including manually retained locks.
    registry.resource_locks.retain(|_, lock| lock.task_id == id);
    for (name, lock) in previous {
        if lock.task_id != id {
            registry.resource_locks.insert(name, lock);
        }
    }
    registry.set_updated_at(now.into());
    Ok(())
}
