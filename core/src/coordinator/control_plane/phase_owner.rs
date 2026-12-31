//! Native phases have no performer PID in the registry. Hold a task-scoped
//! fence from reservation through collection, independent of the provider lease.
use crate::{fs_lock::AdvisoryLock, Result};
use std::path::Path;

pub(crate) fn acquire(root: &Path, task: &str) -> Result<Option<AdvisoryLock>> {
    let name = crate::session_store::digest(task.as_bytes());
    AdvisoryLock::try_acquire(
        &root.join(format!(".macc/state/native-phase-{name}.lock")),
        "native phase owner",
    )
}

pub(crate) fn reserve(root: &Path, task: &str) -> Result<AdvisoryLock> {
    acquire(root, task)?
        .ok_or_else(|| crate::MaccError::Validation(format!("Native phase still owns {task}")))
}

pub(crate) fn busy(root: &Path, task: &crate::coordinator::model::Task) -> Result<bool> {
    if !task.is_active()
        || !matches!(
            task.task_runtime.current_phase.as_deref(),
            Some("review" | "fix" | "test")
        )
    {
        return Ok(false);
    }
    Ok(acquire(root, &task.id)?.is_none())
}
