//! Reviewed task metadata is not permission to accept changed worker bytes or sources.
use super::*;

pub(super) fn from_preview(root: &Path, preview: &Value) -> Result<Option<Value>> {
    let before =
        serde_json::from_value(preview["previous"].clone()).map_err(|e| error(e.to_string()))?;
    let after =
        serde_json::from_value(preview["current"].clone()).map_err(|e| error(e.to_string()))?;
    authorization(root, &before, &after)
}

pub(super) fn authorization(
    root: &Path,
    before: &Checkpoint,
    after: &Checkpoint,
) -> Result<Option<Value>> {
    if before.source_revision != after.source_revision {
        return Ok(None);
    }
    published_sources(root, before, after)
}

// A new reviewer inspects the corrected descendant, not the historical tree.
// Only its contract may carry over, never its execution or acceptance receipt.
pub(crate) fn fresh_review(root: &Path, before: &Checkpoint, after: &Checkpoint) -> Result<bool> {
    if after.role != "reviewer"
        || after.phase != "review"
        || !same_assignment(before, after)
        || !git_state::descends_from(Path::new(&after.worktree), &before.source_revision)
    {
        return Ok(false);
    }
    if before.source_hashes == after.source_hashes
        && ["plan_id", "contract_digest"].iter().all(|field| {
            before.decision_context.as_ref().map(|v| &v[*field])
                == after.decision_context.as_ref().map(|v| &v[*field])
        })
    {
        return Ok(true);
    }
    Ok(published_sources(root, before, after)?.is_some())
}

fn same_assignment(before: &Checkpoint, after: &Checkpoint) -> bool {
    before.project_id == after.project_id
        && before.task_id == after.task_id
        && before.role == after.role
        && before.phase == after.phase
        && before.worktree == after.worktree
        && before.branch == after.branch
}

fn published_sources(
    root: &Path,
    before: &Checkpoint,
    after: &Checkpoint,
) -> Result<Option<Value>> {
    if !same_assignment(before, after) {
        return Ok(None);
    }
    // Contract authority and retained bytes are independent checks. The caller
    // must review changed bytes even when this exact plan transition is authorized.
    let (Some(old), Some(new)) = (&before.decision_context, &after.decision_context) else {
        return Ok(None);
    };
    let Some(transition) = crate::coordinator::decisions::reviewed_checkpoint_transition(
        root,
        &before.task_id,
        old,
        new,
    )?
    else {
        return Ok(None);
    };
    // Both sides must be the exact native scoped PRD projections. A separately
    // edited specification, source file or PRD metadata cannot hitch a ride.
    for (checkpoint, graph) in [
        (before, &transition.before_graph),
        (after, &transition.after_graph),
    ] {
        let expected = projected(graph, &checkpoint.task_id)?;
        let (task, hashes) = git_state::task_sources_from(
            Path::new(&checkpoint.worktree),
            &checkpoint.task_id,
            expected,
        )?;
        if checkpoint.mandatory_task != task || checkpoint.source_hashes != hashes {
            return Ok(None);
        }
    }
    // The projected file is excluded from Git's retained-work digest. Do not
    // overwrite a third, locally edited contract when materializing this revision.
    let (_, local) = git_state::task_sources(Path::new(&before.worktree), &before.task_id)?;
    if local != before.source_hashes && local != after.source_hashes {
        return Err(error(format!(
            "{CODE}: task {} checkpoint {}: the worker's worktree.prd.json matches neither published contract; inspect the local changes before reconciliation",
            before.task_id, before.id
        )));
    }
    Ok(Some(transition.receipt))
}

fn projected(graph: &Value, id: &str) -> Result<Value> {
    let task = graph["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|t| t["id"] == id))
        .ok_or_else(|| error("Reviewed checkpoint task is missing from its historical graph"))?;
    let typed: crate::coordinator::model::PrdTaskInput =
        serde_json::from_value(task.clone()).map_err(|e| error(e.to_string()))?;
    Ok(json!({
        "source_repositories":graph.get("source_repositories").cloned().unwrap_or_else(|| json!({})),
        "integration_policy":graph.get("integration_policy").cloned().unwrap_or_else(|| json!({})),
        "global_constraints":graph.get("global_constraints").cloned().unwrap_or_else(|| json!([])),
        "lot":graph.get("lot").cloned().unwrap_or(Value::Null),"tasks":[typed]
    }))
}

#[cfg(test)]
mod tests;
