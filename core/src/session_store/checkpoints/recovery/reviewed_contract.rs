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
    if before.task_id != after.task_id
        || before.role != after.role
        || before.phase != after.phase
        || before.worktree != after.worktree
        || before.branch != after.branch
        || before.source_revision != after.source_revision
    {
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
