//! Operator actions on a stopped failure. Never hold a lock while prompting.
use super::{load_task_registry, log_ops_action};
use crate::coordinator::{
    control_plane,
    model::{Task, TaskRegistry},
    worker_activity, RuntimeStatus, WorkflowState,
};
use crate::coordinator_storage::{edit_registry, CoordinatorStorageMode};
use crate::{MaccError, ProjectPaths, Result};

#[derive(Clone, Copy)]
pub enum FailureAction<'a> {
    Retry { tool: Option<&'a str> },
    Salvage,
    Abandon,
}

impl FailureAction<'_> {
    pub fn name(self) -> &'static str {
        match self {
            Self::Retry { .. } => "retry",
            Self::Salvage => "salvage",
            Self::Abandon => "abandon",
        }
    }

    fn eligible<'a>(
        self,
        paths: &ProjectPaths,
        registry: &'a TaskRegistry,
        id: &str,
    ) -> Result<&'a Task> {
        let mut matches = registry.tasks.iter().filter(|t| t.id == id);
        let task = matches
            .next()
            .ok_or_else(|| MaccError::Validation(format!("Task not found: {id}")))?;
        if id.trim().is_empty()
            || matches.next().is_some()
            || task.workflow_state() != Some(WorkflowState::Blocked)
            || task.is_human_approval_gate()
            || !worker_activity::idle(task)
        {
            return Err(MaccError::Validation(format!(
                "Cannot {} task {id} in state '{}'. Select one idle blocked task.",
                self.name(),
                task.state
            )));
        }
        worker_activity::ensure_available(&paths.root, registry, task)?;
        if let Self::Retry { .. } = self {
            crate::session_store::checkpoints::recovery::guard_fresh_retry(task)?;
        }
        Ok(task)
    }

    fn change(self, task: &mut Task) {
        let state = match self {
            Self::Salvage => {
                task.set_workflow_state(WorkflowState::ChangesRequested);
                return;
            }
            Self::Retry { tool } => {
                if let Some(tool) = tool {
                    task.tool = Some(tool.to_owned());
                }
                WorkflowState::Todo
            }
            Self::Abandon => WorkflowState::Abandoned,
        };
        task.set_workflow_state(state);
        task.clear_assignment();
        let runtime = task.ensure_runtime();
        runtime.set_status(RuntimeStatus::Idle);
        runtime.pid = None;
        runtime.started_at = None;
        runtime.current_phase = None;
        runtime.clear_last_error_details();
    }
}

/// A confirmation covers only the displayed action and failure, even if a
/// different attempt is blocked by the time the operator answers.
pub fn apply_failure_action(
    paths: &ProjectPaths,
    id: &str,
    action: FailureAction<'_>,
    mut confirm: impl FnMut(&str) -> Result<bool>,
) -> Result<bool> {
    let config = crate::load_canonical_config(&paths.config_path)?;
    let registry = load_task_registry(paths, &config)?;
    let expected = action.eligible(paths, &registry, id)?;
    let prompt = match action {
        FailureAction::Retry { tool: Some(tool) } => format!("Requeue task {id} using {tool}"),
        FailureAction::Retry { tool: None } => format!("Requeue task {id}"),
        FailureAction::Salvage => format!("Preserve work and mark task {id} as changes_requested"),
        FailureAction::Abandon => format!("Clear the assignment and abandon task {id}"),
    };
    if !confirm(&format!("{prompt} [y/N]? "))? {
        return Ok(false);
    }
    if matches!(action, FailureAction::Abandon)
        && !confirm(&format!("Confirm abandonment of task {id} [y/N]? "))?
    {
        return Ok(false);
    }

    let _phase = control_plane::acquire_phase_driver(&paths.root)?;
    let mode = config
        .automation
        .coordinator
        .as_ref()
        .and_then(|c| c.storage_mode.as_deref())
        .unwrap_or("sqlite")
        .parse::<CoordinatorStorageMode>()
        .map_err(MaccError::Validation)?;
    edit_registry(paths, mode, |current| {
        if action.eligible(paths, current, id)? != expected {
            return Err(MaccError::Validation(format!(
                "Task {id} changed during confirmation. Review the current failure."
            )));
        }
        let now = chrono::Utc::now().to_rfc3339();
        let task = current
            .find_task_mut(id)
            .ok_or_else(|| MaccError::Validation(format!("Task not found: {id}")))?;
        action.change(task);
        task.touch_state_changed(&now);
        current.recompute_resource_locks(&now);
        current.set_updated_at(now);
        Ok(())
    })?;
    log_ops_action(paths, action.name(), id)?;
    Ok(true)
}
