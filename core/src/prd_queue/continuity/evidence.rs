//! Distinguish proven delivery, scoped waits and retained integrity failures.
use super::*;

pub(super) fn ids(
    root: &Path,
    progress: &Progress,
    registry: &TaskRegistry,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let store = if registry
        .tasks
        .iter()
        .chain(progress.continuity.parked.values().flat_map(|r| &r.tasks))
        .any(|t| {
            t.state == "blocked"
                && crate::coordinator::phase_diagnostics::decision_wait_id(t).is_some()
        }) {
        decisions::Store::inspect_registered(root)?
    } else {
        None
    };
    let first = first_open(progress);
    let queued: HashSet<_> = progress
        .entries
        .iter()
        .skip(first)
        .flat_map(|entry| &entry.task_ids)
        .collect();
    let mut delivered: BTreeSet<_> = registry
        .external_merged_task_ids
        .iter()
        .filter(|id| !queued.contains(id))
        .cloned()
        .collect();
    let mut waiting = BTreeSet::new();
    for (&index, saved) in progress
        .continuity
        .parked
        .iter()
        .filter(|(index, _)| **index != progress.next)
        .chain(std::iter::once((&progress.next, registry)))
    {
        let Some(entry) = progress.entries.get(index) else {
            return Err(invalid("Invalid retained PRD index"));
        };
        for task in saved
            .tasks
            .iter()
            .filter(|task| entry.task_ids.contains(&task.id))
        {
            if task.satisfies_dependants() {
                delivered.insert(task.id.clone());
                continue;
            }
            // A Git commit alone cannot grant delivery to an incomplete task.
            delivered.remove(&task.id);
            if index != progress.next {
                if task.task_runtime.last_error_code.as_deref() == Some("E904")
                    && task
                        .blocked_on_external
                        .as_ref()
                        .is_none_or(|block| block.validate().is_err())
                {
                    return Err(invalid(format!("Retained task '{}' has no valid external resumption condition; propose a reviewed repair before continuing", task.id)));
                }
                if task.is_active()
                    || task
                        .task_runtime
                        .pid
                        .is_some_and(crate::coordinator::helpers::is_pid_running)
                {
                    return Err(invalid(format!("Retained task '{}' is still active; inspect its worker before continuing the queue", task.id)));
                }
                if task.state == "blocked"
                    && task.task_runtime.last_error_code.is_some()
                    && !matches!(
                        task.task_runtime.last_error_code.as_deref(),
                        Some("E904" | "E905")
                    )
                {
                    let unavailable_decision = match (
                        store.as_ref(),
                        crate::coordinator::phase_diagnostics::decision_wait_id(task),
                    ) {
                        (Some(store), Some(id)) => {
                            let decision = store.decision(id)?;
                            let plan = store.plan(&decision.plan_id)?;
                            (unavailable(&decision)
                                || matches!(
                                    decision.status.as_str(),
                                    "resolved"
                                        | "superseded"
                                        | "awaiting_effects"
                                        | "investigating_requested"
                                ))
                                && matches!(
                                    task.task_runtime.last_error_code.as_deref(),
                                    None | Some("E903")
                                )
                                && task.task_runtime.last_error_origin.as_deref()
                                    != Some("decision_context_refresh")
                                && decision.request.task_id == task.id
                                && plan_matches(root, &plan, entry)
                        }
                        _ => false,
                    };
                    if !unavailable_decision {
                        return Err(invalid(format!("Retained task '{}' has an integrity or execution block ({}), not a cleared external prerequisite; inspect its cause before continuing the queue", task.id, task.task_runtime.last_error_code.as_deref().unwrap_or("unknown"))));
                    }
                }
                waiting.insert(task.id.clone());
                continue;
            }
            if task.state != "blocked" {
                continue;
            }
            if task.task_runtime.last_error_code.as_deref() == Some("E904")
                && task
                    .blocked_on_external
                    .as_ref()
                    .is_some_and(|block| block.validate().is_ok())
                && !task.external_block_is_cleared()
            {
                waiting.insert(task.id.clone());
                continue;
            }
            let Some(id) = crate::coordinator::phase_diagnostics::decision_wait_id(task) else {
                continue;
            };
            if !matches!(
                task.task_runtime.last_error_code.as_deref(),
                None | Some("E903")
            ) || task.task_runtime.last_error_origin.as_deref()
                == Some("decision_context_refresh")
            {
                continue;
            }
            if let Some(store) = &store {
                let decision = store.decision(id)?;
                let plan = store.plan(&decision.plan_id)?;
                if unavailable(&decision)
                    && !store.project_instruction_reconciled_for_plan(&decision, &plan)?
                    && decision.request.task_id == task.id
                    && saved
                        .extra
                        .get("decision_plan_id")
                        .and_then(Value::as_str)
                        .is_none_or(|id| id == plan.id)
                    && plan_matches(root, &plan, entry)
                {
                    waiting.insert(task.id.clone());
                }
            }
        }
    }
    for &index in &progress.continuity.delivered {
        let entry = progress
            .entries
            .get(index)
            .ok_or_else(|| invalid("Invalid delivered PRD index"))?;
        let proof: TaskRegistry = serde_json::from_slice(&read(
            &root.join(format!(".macc/state/prd-queue-completed-{index}.json")),
        )?)
        .map_err(|e| invalid(e.to_string()))?;
        delivered.extend(
            proof
                .tasks
                .iter()
                .filter(|t| t.satisfies_dependants() && entry.task_ids.contains(&t.id))
                .map(|t| t.id.clone()),
        );
    }
    // Before the first parked entry, the ordinary cursor still proves delivery.
    for entry in progress.entries.iter().take(first) {
        delivered.extend(entry.task_ids.iter().cloned());
    }
    for (index, entry) in progress
        .entries
        .iter()
        .enumerate()
        .take(progress.next)
        .skip(first)
    {
        if progress.continuity.delivered.contains(&index)
            || progress.continuity.parked.contains_key(&index)
        {
            continue;
        }
        for id in &entry.task_ids {
            delivered.remove(id);
            waiting.insert(id.clone());
        }
    }
    Ok((delivered, waiting))
}
