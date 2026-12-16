//! Reservations outlive the active PRD when a worker's work is retained.
use super::*;
use crate::coordinator::{model::Task, RuntimeStatus};

pub(super) fn idle(task: &Task) -> bool {
    !task.is_active()
        && !matches!(
            task.runtime_status(),
            RuntimeStatus::Running | RuntimeStatus::Dispatched
        )
        && !task
            .task_runtime
            .pid
            .is_some_and(crate::coordinator::helpers::is_pid_running)
        && !task
            .task_runtime
            .performer_group
            .as_ref()
            .is_some_and(|group| group.has_live_members().unwrap_or(true))
}

// Older PRDs do not declare a retention policy. Preserve conventional
// equipment reservations without coupling scheduling to an adapter or project.
fn equipment(name: &str) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| {
            [
                "device", "lab", "hardware", "fixture", "bench", "tablet", "phone",
            ]
            .iter()
            .any(|kind| part.eq_ignore_ascii_case(kind))
        })
}

// Only verified queue waits may lend execution locks. The worktree itself
// stays assigned independently of the resource map.
fn suspended(task: &Task) -> bool {
    task.state == "blocked"
        && idle(task)
        && (crate::coordinator::phase_diagnostics::blocked_decision_id(task).is_some()
            || task.task_runtime.last_error_code.as_deref() == Some("E904")
                && task
                    .blocked_on_external
                    .as_ref()
                    .is_some_and(|b| b.validate().is_ok()))
}

pub(super) fn install(root: &Path, progress: &Progress, registry: &mut TaskRegistry) -> Result<()> {
    let locks = reserved(root, progress, registry, Some(progress.next))?;
    registry.extra.insert(
        "queue_resource_reservations".into(),
        serde_json::json!(locks),
    );
    Ok(())
}

pub(super) fn reserved(
    root: &Path,
    progress: &Progress,
    active: &TaskRegistry,
    exclude: Option<usize>,
) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for (index, registry) in progress
        .continuity
        .parked
        .iter()
        .filter(|(index, _)| **index != progress.next)
        .map(|(index, registry)| (*index, registry))
        .chain(std::iter::once((progress.next, active)))
        .filter(|(index, _)| Some(*index) != exclude)
    {
        for task in registry
            .tasks
            .iter()
            .filter(|t| !t.satisfies_dependants() && t.has_worktree_attached())
        {
            let retained = task.retained_resources.as_ref();
            if retained.is_some_and(|names| {
                names
                    .iter()
                    .any(|r| r.trim().is_empty() || !task.exclusive_resources.contains(r))
            }) {
                return Err(invalid(format!(
                    "Invalid retained_resources for {}",
                    task.id
                )));
            }
            let waiting = suspended(task)
                && match task.worktree_path() {
                    Some(path) => !crate::session_store::worktree_leased(root, path)?,
                    _ => false,
                };
            for resource in task.exclusive_resources.iter().filter(|r| !r.is_empty()) {
                if waiting
                    && !retained
                        .map_or_else(|| equipment(resource), |names| names.contains(resource))
                {
                    continue;
                }
                if result
                    .insert(resource.clone(), task.id.clone())
                    .is_some_and(|owner| owner != task.id)
                {
                    return Err(invalid(format!("Retained PRD {index} conflicts over exclusive resource '{resource}'; inspect retained workers before continuing")));
                }
            }
        }
    }
    Ok(result)
}
