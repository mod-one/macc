//! Final checkpoint verification before publishing the retained phase.
use super::*;

#[derive(Serialize, Deserialize)]
pub(in crate::session_store::checkpoints::recovery) struct Proof {
    pub sha256: String,
    pub(super) tree: String,
    pub(super) index: String,
    pub(super) claim: Option<String>,
}

/// The updated checkpoint can become durable before the registry. Do not
/// reapply the transfer or infer that the worker has acknowledged it.
pub(crate) fn finalize(root: &Path, task: &mut Task, base: &str) -> Result<()> {
    if !has_task_checkpoint(root, &task.id)? {
        return Ok(());
    }
    let current = |task: &Task| -> Result<Option<Checkpoint>> {
        let _guard = lock(root)?;
        let (db, a) = db::active(root)?;
        let ids = active::ids(root, &db, &a.project_id, &task.id, true)?;
        ids.first().map(|id| load(&db, id)).transpose()
    };
    let Some(mut checkpoint) = current(task)? else {
        return Ok(());
    };
    if checkpoint.source_revision != base {
        resume_task_context(root, task)?;
        checkpoint =
            current(task)?.ok_or_else(|| error("Checkpoint disappeared after Git handoff"))?;
    }
    let worker = Path::new(&checkpoint.worktree);
    if checkpoint.source_revision != base
        || task.worktree_path() != Some(&checkpoint.worktree)
        || task.branch() != Some(&checkpoint.branch)
        || git(worker, &["symbolic-ref", "--short", "HEAD"])? != checkpoint.branch
        || crate::git::head_commit(worker)? != base
    {
        return Err(error(format!(
            "{CODE}: task {} checkpoint {} does not match final checkout {base}; work preserved",
            task.id, checkpoint.id
        )));
    }
    if checkpoint.reason == VERIFIED {
        verify_published(&checkpoint, task)?;
        // Persist the exact verified owner with the registry. A dev dispatch
        // allocates a fresh claim before the final preflight reads this proof.
        let binding = owner_binding(&checkpoint, task);
        task.task_runtime.extra.insert(OWNER.into(), binding);
    }
    Ok(())
}

const OWNER: &str = "verified_handoff_owner";

fn owner_binding(checkpoint: &Checkpoint, task: &Task) -> Value {
    json!({
        "checkpoint": checkpoint.id,
        "source": checkpoint.validation["git_handoff"]["claim"],
        "claim": task.task_runtime.claim_id,
        "revision": checkpoint.source_revision,
        "phase": checkpoint.phase,
    })
}

/// Transfer only as part of the same registry write that replaces the claim.
/// A changed claim outside the coordinator's dispatch transition remains invalid.
pub(crate) fn transfer_claim(
    task: &mut Task,
    update: &crate::coordinator::engine::DispatchClaimUpdate,
) {
    let Some(mut owner) = task.task_runtime.extra.remove(OWNER) else {
        return;
    };
    if task.id == update.task_id
        && owner["phase"] == update.phase
        && task.branch() == Some(&update.branch)
        && task.worktree_path() == Some(&update.worktree_path)
        && owner["revision"] == update.last_commit
        && owner["claim"] == json!(task.task_runtime.claim_id)
    {
        owner["claim"] = json!(update.session_id);
        task.task_runtime.extra.insert(OWNER.into(), owner);
    }
}

/// A prepared invocation replaces the handoff in session history, but does
/// not authorize a new claim. Keep this fence on later launch checks too.
pub(super) fn verify_invocation_owner(root: &Path, invocation: &Value) -> Result<()> {
    let registry = maintenance::registry(root)?;
    let Some(task) = invocation["task_id"]
        .as_str()
        .and_then(|id| registry.find_task(id))
    else {
        return Ok(());
    };
    let Some(owner) = task.task_runtime.extra.get(OWNER) else {
        return Ok(());
    };
    if owner["phase"] == invocation["phase"]
        && owner["revision"] == invocation["source_revision"]
        && owner["claim"] != json!(task.task_runtime.claim_id)
    {
        return Err(error(format!(
            "{CODE}: unverified retained claim change for {}",
            task.id
        )));
    }
    Ok(())
}

pub(in crate::session_store::checkpoints::recovery) fn verify_published(
    checkpoint: &Checkpoint,
    task: &Task,
) -> Result<()> {
    let proof: Proof = serde_json::from_value(checkpoint.validation["git_handoff"].clone())
        .map_err(|e| error(e.to_string()))?;
    let path = Path::new(&checkpoint.worktree);
    checkout::available(path, &checkpoint.branch)?;
    let claim_matches = match task.task_runtime.extra.get(OWNER) {
        Some(owner) if owner["checkpoint"] == checkpoint.id => {
            *owner == owner_binding(checkpoint, task)
        }
        // The checkpoint may have committed just before the registry write.
        _ => proof.claim == task.task_runtime.claim_id,
    };
    if !claim_matches
        || task.worktree_path() != Some(&checkpoint.worktree)
        || task.branch() != Some(&checkpoint.branch)
        || crate::git::worktree_index_tree(path)? != proof.index
        || crate::git::worktree_content_tree(path)? != proof.tree
    {
        return Err(error(format!(
            "{CODE}: retained claim, index or files changed after Git handoff for checkpoint {}",
            checkpoint.id
        )));
    }
    Ok(())
}
