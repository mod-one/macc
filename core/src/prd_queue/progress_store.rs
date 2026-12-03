//! Short publication fence, separate from the coordinator's lifetime queue lock.
use super::*;
use crate::fs_lock::AdvisoryLock;
use std::time::Duration;

pub(super) fn lock(root: &Path) -> Result<AdvisoryLock> {
    AdvisoryLock::acquire(
        &root.join(".macc/state/prd-queue-progress.lock"),
        Duration::from_secs(5),
        "PRD progress publication",
    )
}

pub(super) fn save_refreshed(root: &Path, progress: &mut Progress) -> Result<()> {
    let guard = lock(root)?;
    // The owner retains runtime/cursor authority. Only the exact published,
    // versioned graph may refresh definitions from its long-lived snapshot.
    super::plan_registry::refresh_published_contracts(root, progress)?;
    save_locked(root, progress, &guard)
}

pub(super) fn save_locked(root: &Path, progress: &Progress, guard: &AdvisoryLock) -> Result<()> {
    if guard.path() != root.join(".macc/state/prd-queue-progress.lock") {
        return Err(invalid("PRD progress requires its publication fence"));
    }
    let path = state_path(root);
    let bytes = serde_json::to_vec_pretty(progress).map_err(|e| invalid(e.to_string()))?;
    crate::atomic_write(&crate::ProjectPaths::from_root(root), &path, &bytes)
}
