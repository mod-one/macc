//! Older coordinators stopped the entire queue when starting a retained
//! native phase. Use the old reason to select a candidate, never as proof
//! that a historical owner still has the resource.
use super::{
    reporting::{ResourceWait, RESOURCE_WAIT},
    Entry,
};
use crate::coordinator::{model::TaskRegistry, worker_activity};
use crate::{config::CoordinatorConfig, Result};
use std::path::Path;

pub(super) fn recheck(
    root: &Path,
    config: &CoordinatorConfig,
    entry: &Entry,
    registry: &TaskRegistry,
    reason: &str,
) -> Result<Option<ResourceWait>> {
    let Some((id, prior)) = reason
        .strip_prefix("Validation error: ")
        .unwrap_or(reason)
        .strip_prefix(RESOURCE_WAIT)
        .and_then(|r| r.strip_prefix(" task "))
        .and_then(|r| r.split_once(" awaits "))
    else {
        return Ok(None);
    };
    let Some(task) = registry.find_task(id) else {
        return Ok(None);
    };
    if !entry.task_ids.contains(&task.id)
        || !task.is_active()
        || task.manual_review_held()
        || !task.has_worktree_attached()
        || task.branch().is_none()
        || task
            .task_runtime
            .claim_id
            .as_deref()
            .is_none_or(str::is_empty)
        || task.task_runtime.extra.contains_key("decision_wait")
        || task.is_human_approval_gate()
        || !task.external_block_is_cleared()
        || !matches!(
            task.state.as_str(),
            "changes_requested" | "testing" | "reviewing" | "in_progress"
        )
        || (task.state == "changes_requested"
            && crate::coordinator::review_budget::ensure_resume_available(
                task,
                config.max_review_cycles,
            )
            .is_err())
        || !(prior.starts_with("worktree ")
            || task.exclusive_resources.iter().any(|resource| {
                !resource.is_empty()
                    && prior
                        .strip_prefix(resource)
                        .is_some_and(|s| s.starts_with(' '))
            }))
    {
        return Ok(None);
    }
    let satisfied = crate::coordinator::task_selector::effective_dependency_ids(
        registry,
        registry.external_merged_task_ids.iter(),
    );
    if task.dependencies.iter().any(|d| !satisfied.contains(d)) {
        return Ok(None);
    }
    let mut wait = ResourceWait {
        owners: vec![],
        released_tasks: vec![],
    };
    // A previous run still draining cannot safely be replaced. Do not send
    // signals to it, reclaim the group, or requeue the retained correction.
    for peer in registry
        .tasks
        .iter()
        .filter(|t| t.is_active() && entry.task_ids.contains(&t.id))
    {
        if worker_activity::occupied(root, peer)? {
            wait.owners
                .push(format!("{} still owns its worker", peer.id));
        }
    }
    match worker_activity::ensure_available(root, registry, task) {
        Ok(()) if wait.owners.is_empty() => {
            wait.owners.push(prior.to_owned());
            wait.released_tasks.push(id.to_owned());
        }
        Ok(()) => {}
        Err(e) if super::reporting::is_resource_wait(&e.to_string()) => {
            wait.owners.push(e.to_string())
        }
        Err(e) => return Err(e),
    }
    Ok(Some(wait))
}
