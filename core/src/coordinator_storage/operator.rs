//! Interactive decisions are bound to one task, never to the age of a list page.
use super::{edit_registry_at, CoordinatorReader, MaccError, Result, Task, TaskRegistry};
use crate::coordinator::{
    control, failure_retry::Retry, review_budget, task_selector, worker_activity, RuntimeStatus,
    WorkflowState,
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
    Review {
        limit: Option<usize>,
        testing_enabled: bool,
    },
}

impl Action {
    fn apply(
        self,
        registry: &mut TaskRegistry,
        index: usize,
        reader: &CoordinatorReader,
        now: &str,
    ) -> Result<()> {
        let task = &mut registry.tasks[index];
        task.require_released()
            .map_err(|e| conflict(e.to_string()))?;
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
                // Preserve the existing prelaunch/E902 validation response.
                recovery::guard_fresh_retry(task)?;
                let limit = reader.max_review_cycles;
                let plan = Retry::checked(&reader.root, registry, &registry.tasks[index], limit)
                    .map_err(|e| conflict(e.to_string()))?;
                return plan.apply(&mut registry.tasks[index], limit, now);
            }
            Self::Abandon => task.set_workflow_state(WorkflowState::Abandoned),
            Self::Reassign(tool) => {
                if !matches!(state, Some(WorkflowState::Todo | WorkflowState::Blocked)) {
                    return Err(conflict(format!(
                        "Task {} cannot be reassigned from {}",
                        task.id, task.state
                    )));
                }
                if tool.trim().is_empty() {
                    return Err(MaccError::Validation(
                        "reassign action requires a non-empty tool".into(),
                    ));
                }
                task.tool = Some(tool.trim().to_owned());
                task.updated_at = Some(now.into());
                return Ok(());
            }
            Self::Testing | Self::Review { .. } => {
                self.request_phase(task)?;
                task.updated_at = Some(now.into());
                return Ok(());
            }
        }
        task.touch_state_changed(now);
        task.clear_failed_assignment();
        Ok(())
    }

    // A request is not a phase result. The driver owns the launch, budget
    // reservation, and transition after the matching worker returns.
    fn request_phase(self, task: &mut Task) -> Result<()> {
        let rt = &task.task_runtime;
        let completed = (task.workflow_state(), rt.current_phase.as_deref());
        let candidate = matches!(
            completed,
            (Some(WorkflowState::InProgress), Some("dev" | "fix"))
        );
        let tested = matches!(completed, (Some(WorkflowState::Testing), Some("test")));
        if let Self::Review { limit, .. } = self {
            review_budget::ensure_review_available(task, limit)
                .map_err(|e| conflict(e.to_string()))?;
        }
        if rt.status() != RuntimeStatus::PhaseDone
            || rt.last_error_code.is_some()
            || rt.last_error.is_some()
            || rt.last_error_message.is_some()
            || !rt.unmet_preconditions.is_empty()
            || rt.merge_result_pending == Some(true)
            || rt.reserved_review_attempts() > 0
            || rt.correction_pending()
            || rt.test_requested()
            || rt.extra.contains_key("decision_wait")
            || rt.extra.contains_key("compliance_correction_pending")
            || rt.completion_kind.as_deref() == Some("error_with_changes")
            || task.blocked_on_external.is_some() && !task.external_block_is_cleared()
            || [task.branch(), task.worktree_path(), rt.claim_id.as_deref()]
                .iter()
                .any(|v| v.is_none_or(|s| s.trim().is_empty()))
        {
            return Err(conflict(format!(
                "Task {} needs an assigned, completed phase with no pending work or holds. Resolve the current failure or correction first.", task.id
            )));
        }
        match self {
            Self::Testing if candidate => task.task_runtime.request_test(),
            Self::Review {
                testing_enabled, ..
            } if (tested || (candidate && !testing_enabled))
                && !rt.extra.contains_key("review_refresh_required") =>
            {
                task.task_runtime.extra.insert(
                    "review_refresh_required".into(),
                    serde_json::json!("Operator requested review"),
                );
            }
            _ => {
                return Err(conflict(format!(
                    "Task {} cannot run that phase from {}. Complete the preceding phases first.",
                    task.id, task.state
                )))
            }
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
    let phase = matches!(action, Action::Testing | Action::Review { .. });
    let _driver = if phase {
        let guard = crate::coordinator::control_plane::acquire_phase_driver(&reader.root)
            .map_err(|e| conflict(e.to_string()))?;
        if let Some(wait) = crate::coordinator::decisions::pending_for_task(&reader.root, id)? {
            return Err(conflict(wait.reason()));
        }
        Some(guard)
    } else {
        None
    };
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
        let now = chrono::Utc::now().to_rfc3339();
        if phase {
            let satisfied = task_selector::effective_dependency_ids(
                registry,
                registry.external_merged_task_ids.iter(),
            );
            if task.dependencies.iter().any(|id| !satisfied.contains(id))
                || crate::coordinator::rate_limit::is_task_delayed(task, &now)
            {
                return Err(conflict(format!(
                    "Task {id} is delayed or waiting for dependencies"
                )));
            }
            worker_activity::ensure_available(&reader.root, registry, task)
                .map_err(|e| conflict(e.to_string()))?;
        }
        action.apply(registry, index, reader, &now)?;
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
            if let Some(hold) = expected.get("manual_review_hold").and_then(|v| v.as_str()) {
                if !task.matches_review_hold(hold) {
                    return Err(conflict(format!(
                        "Cannot overwrite the manual review hold on task {}",
                        task.id
                    )));
                }
            }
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
    let revision = uuid::Uuid::new_v4();
    let token = match registry
        .find_task(id)
        .and_then(|t| t.task_runtime.manual_review_hold.as_ref())
    {
        Some(hold) => serde_json::json!({"revision":revision,"manual_review_hold":hold.id}),
        None => serde_json::json!(revision),
    };
    let edits = registry
        .extra
        .entry(EDITS.to_owned())
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| conflict("Invalid operator revision metadata"))?;
    edits.insert(id.to_owned(), token);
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
