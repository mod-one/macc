//! Reservations outlive the active PRD when a worker's work is retained.
use super::*;
use crate::coordinator::model::Task;
pub(super) use crate::coordinator::worker_activity::idle;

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
            // The active PRD may retain several failed candidates for the
            // same resource. Their execution claims ended with their workers.
            // A parked plan and a verified external wait retain their policy.
            let local_candidate = index == progress.next
                && matches!(task.state.as_str(), "todo" | "blocked")
                && task.blocked_on_external.is_none()
                && crate::coordinator::phase_diagnostics::blocked_decision_id(task).is_none();
            let waiting = if (local_candidate || suspended(task)) && idle(task) {
                match task.worktree_path() {
                    Some(path) => !crate::session_store::occupancy::inspect(root, path, registry)?
                        .is_some_and(|owner| owner.holds_resources_for(&task.id)),
                    None => false,
                }
            } else {
                false
            };
            if local_candidate && waiting {
                continue;
            }
            for resource in task.exclusive_resources.iter().filter(|r| !r.is_empty()) {
                if waiting
                    && !retained
                        .map_or_else(|| equipment(resource), |names| names.contains(resource))
                {
                    continue;
                }
                if let Some(owner) = result.insert(resource.clone(), task.id.clone()) {
                    if owner != task.id {
                        return Err(invalid(format!("{} PRD {} conflicts over exclusive resource '{resource}' held by {owner} and {}. Waiting for release.", super::super::reporting::RESOURCE_WAIT, index + 1, task.id)));
                    }
                }
            }
        }
    }
    Ok(result)
}
