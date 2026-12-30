//! Operator actions on a stopped failure. Never hold a lock while prompting.
mod inspect;
pub use inspect::inspect_diff;

use super::{load_task_registry, log_ops_action};
use crate::coordinator::{
    control_plane,
    failure_retry::Retry,
    model::{Task, TaskRegistry},
    worker_activity, RuntimeStatus, WorkflowState,
};
use crate::coordinator_storage::{edit_registry, CoordinatorStorageMode};
use crate::{MaccError, ProjectPaths, Result};

#[derive(Clone, Copy)]
pub enum FailureAction<'a> {
    Retry { tool: Option<&'a str> },
    Salvage,
    Release { hold: &'a str, evidence: &'a str },
    Abandon,
}

impl FailureAction<'_> {
    pub fn name(self) -> &'static str {
        match self {
            Self::Retry { .. } => "retry",
            Self::Salvage => "salvage",
            Self::Release { .. } => "release",
            Self::Abandon => "abandon",
        }
    }

    fn eligible<'a>(
        self,
        paths: &ProjectPaths,
        registry: &'a TaskRegistry,
        id: &str,
        limit: Option<usize>,
    ) -> Result<(&'a Task, Option<Retry>)> {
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
        match self {
            Self::Release { hold, evidence } => task.check_release(hold, evidence)?,
            _ => task.require_released()?,
        }
        let retry = if let Self::Retry { .. } = self {
            Some(Retry::checked(&paths.root, registry, task, limit)?)
        } else {
            worker_activity::ensure_available(&paths.root, registry, task)?;
            None
        };
        Ok((task, retry))
    }

    fn change(
        self,
        task: &mut Task,
        retry: Option<Retry>,
        limit: Option<usize>,
        now: &str,
    ) -> Result<()> {
        match self {
            Self::Salvage => {
                task.hold_for_review(now);
                return Ok(());
            }
            Self::Release { hold, evidence } => return task.release_review(hold, evidence, now),
            Self::Retry { tool } => {
                if let Some(tool) = tool {
                    task.tool = Some(tool.to_owned());
                }
                return retry
                    .ok_or_else(|| MaccError::Validation("Retry was not validated".into()))?
                    .apply(task, limit, now);
            }
            Self::Abandon => task.set_workflow_state(WorkflowState::Abandoned),
        }
        task.clear_assignment();
        let runtime = task.ensure_runtime();
        runtime.set_status(RuntimeStatus::Idle);
        runtime.pid = None;
        runtime.started_at = None;
        runtime.current_phase = None;
        runtime.clear_last_error_details();
        task.touch_state_changed(now);
        Ok(())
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
    let limit = config
        .automation
        .coordinator
        .as_ref()
        .and_then(|cfg| cfg.max_review_cycles);
    let (expected, retry) = action.eligible(paths, &registry, id, limit)?;
    let prompt = match action {
        FailureAction::Retry { tool } if retry != Some(Retry::Fresh) => {
            let suffix = tool.map(|t| format!(" using {t}")).unwrap_or_default();
            format!(
                "Resume retained {} for task {id}{suffix}",
                expected.current_phase()
            )
        }
        FailureAction::Retry { tool: Some(tool) } => format!("Requeue task {id} using {tool}"),
        FailureAction::Retry { tool: None } => format!("Requeue task {id}"),
        FailureAction::Salvage => format!("Preserve work and hold task {id} for manual review"),
        FailureAction::Release {hold,..} => format!("Record review and release hold {hold} on task {id}, leaving the original failure blocked"),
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
    if matches!(action, FailureAction::Retry { .. })
        && crate::load_canonical_config(&paths.config_path)?
            .automation
            .coordinator
            .as_ref()
            .and_then(|cfg| cfg.max_review_cycles)
            != limit
    {
        return Err(MaccError::Validation(
            "Review limit changed during confirmation. Inspect the current failure.".into(),
        ));
    }
    let mode = config
        .automation
        .coordinator
        .as_ref()
        .and_then(|c| c.storage_mode.as_deref())
        .unwrap_or("sqlite")
        .parse::<CoordinatorStorageMode>()
        .map_err(MaccError::Validation)?;
    edit_registry(paths, mode, |current| {
        if action.eligible(paths, current, id, limit)? != (expected, retry) {
            return Err(MaccError::Validation(format!(
                "Task {id} changed during confirmation. Review the current failure."
            )));
        }
        let now = chrono::Utc::now().to_rfc3339();
        let task = current
            .find_task_mut(id)
            .ok_or_else(|| MaccError::Validation(format!("Task not found: {id}")))?;
        action.change(task, retry, limit, &now)?;
        crate::coordinator_storage::operator::reconcile(current, id, &now)?;
        Ok(())
    })?;
    log_ops_action(paths, action.name(), id)?;
    Ok(true)
}
