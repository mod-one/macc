//! Distinguish proven delivery, scoped waits and retained integrity failures.
use super::*;
use crate::coordinator::{model::Task, phase_diagnostics::blocked_decision_id};

/// A parked snapshot may still refer to a decision answered while another PRD runs.
/// Only an outstanding decision can explain parking the active PRD.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::prd_queue) enum DecisionWait {
    Outstanding,
    // Recognize a valid binding in an already parked PRD without making an
    // ordinary product decision a reason to park the active PRD.
    PendingHuman,
    Answered { projected: bool },
}

pub(in crate::prd_queue) fn registered_wait(
    root: &Path,
    entry: &Entry,
    registry: &TaskRegistry,
    task: &Task,
    authority: Option<(&decisions::Store, &str)>,
) -> Result<Option<DecisionWait>> {
    let (Some((store, reference)), Some(id)) = (authority, blocked_decision_id(task)) else {
        return Ok(None);
    };
    let decision = store.decision(id)?;
    let owner = decision.request.task_id.as_str();
    let recorded_owner = task
        .task_runtime
        .extra
        .get("decision_wait_owner")
        .and_then(Value::as_str);
    if recorded_owner.is_some_and(|recorded| recorded != owner) {
        return Ok(None);
    }
    let plan = store.plan(&decision.plan_id)?;
    if plan.reference_branch != reference
        || !plan_matches(root, &plan, entry)
        || registry
            .extra
            .get("decision_plan_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id != plan.id)
    {
        return Ok(None);
    }
    if task.id != owner {
        // A consumer needs its own native projection and the owner's matching wait.
        // Validate the scope against the same graph used to propagate the request.
        if recorded_owner != Some(owner)
            || task.task_runtime.last_error_code.as_deref() != Some("E903")
            || task.task_runtime.last_error_origin.as_deref() != Some("decisions")
            || !entry.task_ids.iter().any(|id| id == owner)
            || !registry.find_task(owner).is_some_and(|root| {
                blocked_decision_id(root) == Some(id)
                    || (root.state == "todo"
                        && root
                            .task_runtime
                            .extra
                            .get("decision_wait_status")
                            .is_some_and(|v| v == "resolved")
                        && crate::coordinator::phase_diagnostics::decision_wait_id(root)
                            == Some(id))
            })
            || !store.decision_applies(&plan, &decision, &task.id)?
        {
            return Ok(None);
        }
    }
    let answered = DecisionWait::Answered {
        projected: plan.projected_version == plan.graph_version,
    };
    if store.project_instruction_reconciled_for_plan(&decision, &plan)? {
        return Ok(Some(answered));
    }
    if unavailable(&decision) {
        return Ok(Some(DecisionWait::Outstanding));
    }
    if decision.status == "pending_human" {
        return Ok(Some(DecisionWait::PendingHuman));
    }
    Ok(matches!(
        decision.status.as_str(),
        "resolved" | "superseded" | "awaiting_effects" | "investigating_requested"
    )
    .then_some(answered))
}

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
    let reference = if store.is_some() {
        let config = crate::load_canonical_config(&ProjectPaths::from_root(root).config_path)?;
        Some(
            CoordinatorConfigResolved::resolve(config.automation.coordinator.as_ref())
                .reference_branch,
        )
    } else {
        None
    };
    let authority = store.as_ref().zip(reference.as_deref());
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
                if !super::resources::idle(task) {
                    return Err(invalid(format!("Retained task '{}' is still active; inspect its worker before continuing the queue", task.id)));
                }
                if task.state == "blocked"
                    && (task.task_runtime.last_error_code.is_some()
                        || blocked_decision_id(task).is_some())
                    && !matches!(
                        task.task_runtime.last_error_code.as_deref(),
                        Some("E904" | "E905")
                    )
                {
                    if registered_wait(root, entry, saved, task, authority)?.is_none() {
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
            if registered_wait(root, entry, saved, task, authority)?
                == Some(DecisionWait::Outstanding)
            {
                waiting.insert(task.id.clone());
            }
        }
    }
    for &index in &progress.continuity.delivered {
        let entry = progress
            .entries
            .get(index)
            .ok_or_else(|| invalid("Invalid delivered PRD index"))?;
        if !super::super::delivery::archived_credit(
            root,
            index,
            entry,
            &mut delivered,
            &mut waiting,
        )? {
            return Err(invalid(format!(
                "Missing delivery evidence for {}",
                entry.path
            )));
        }
    }
    for (index, entry) in progress.entries.iter().take(first).enumerate() {
        super::super::delivery::archived_credit(root, index, entry, &mut delivered, &mut waiting)?;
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
