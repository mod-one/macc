//! A newer invocation may replace a verified handoff during a launch preview.
//! Preserve the original authority across retries, even if preparation repeats.
use super::*;
use crate::coordinator::model::Task;

pub(crate) struct Replacement {
    pub original: String,
    pub current: String,
    pub claim: Option<String>,
}

impl Replacement {
    /// Called only after checking for fresh execution receipts and re-running
    /// the normal decision preview. A replacement alone never transfers a claim.
    pub(crate) fn verify(&self, root: &Path, task: &Task) -> Result<()> {
        let original = get(root, &self.original)?;
        // invocation_started has no copy of the transfer receipt. Check the
        // original index and retained files outside the project lock, then
        // fence that result against a further publication or lease.
        let proof = if original.reason == handoff::VERIFIED {
            handoff::verify_published(&original, task)
        } else if self.claim != task.task_runtime.claim_id {
            Err(error(format!(
                "{CODE}: unverified retained claim change for {}",
                task.id
            )))
        } else {
            Ok(())
        };
        let current = {
            let _guard = lock(root)?;
            let (db, current) = inspection::idle_checkpoint(root, &self.current)?;
            crate::session_store::leases::capture_idle(&db, &current.worktree, Some(&task.id))?;
            current
        };
        if current.task_id != task.id
            || original.role != current.role
            || original.phase != current.phase
            || !same_source(&original, &current)
            || original.source_revision != current.source_revision
            || original.worktree_dirty_digest != current.worktree_dirty_digest
            || original.worktree_content_digest != current.worktree_content_digest
        {
            return Err(error(format!(
                "{CODE}: task {} changed retained work or authority between checkpoints {} and {}; inspect before resuming",
                task.id, original.id, current.id
            )));
        }
        let registry = maintenance::registry(root)?;
        let owner = registry
            .find_task(&task.id)
            .ok_or_else(|| error("Missing retained task owner"))?;
        if owner.task_runtime.claim_id != task.task_runtime.claim_id
            || owner.worktree_path() != task.worktree_path()
            || owner.branch() != task.branch()
            || owner.task_runtime.current_phase != task.task_runtime.current_phase
        {
            return Err(error(format!(
                "{CODE}: retained owner changed during checkpoint preview for {}",
                task.id
            )));
        }
        proof
    }
}
