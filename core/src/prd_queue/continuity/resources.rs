//! Reservations outlive the active PRD when a worker's work is retained.
use super::*;

pub(super) fn reserved(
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
            for resource in task.exclusive_resources.iter().filter(|r| !r.is_empty()) {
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
