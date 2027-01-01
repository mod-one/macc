//! Short authority sections serialize acquisition with lease/dispatch checks.
//! Never wait for a capture under authority: the capturer needs it to publish.
use super::*;
use crate::fs_lock::AdvisoryLock;
use std::path::PathBuf;

fn task_key(root: &Path, task: &str) -> PathBuf {
    root.join(".macc/state")
        .join(format!("checkpoint-task-{}.lock", digest(task.as_bytes())))
}

fn worker_key(root: &Path, worker: &Path) -> PathBuf {
    let path = worker.canonicalize().unwrap_or_else(|_| worker.to_owned());
    root.join(".macc/state").join(format!(
        "checkpoint-{}.lock",
        digest(path.as_os_str().as_encoded_bytes())
    ))
}

const BUSY: &str = "checkpoint_capture_busy";

fn message() -> String {
    format!(
        "{} Checkpoint capture in progress for this task or worktree; retry after publication",
        crate::prd_queue::reporting::RESOURCE_WAIT
    )
}

pub(crate) fn capture_wait(cause: &MaccError) -> bool {
    matches!(cause, MaccError::Coordinator { code: BUSY, .. })
}

/// Only used to recognize the exact diagnostic persisted before typed waits.
pub(crate) fn legacy_capture_error() -> MaccError {
    error(message())
}

fn claim(key: &Path) -> Result<AdvisoryLock> {
    AdvisoryLock::try_acquire(key, "checkpoint capture")?.ok_or_else(|| MaccError::Coordinator {
        code: BUSY,
        message: message(),
    })
}

fn available(key: &Path) -> Result<()> {
    // All writers start under authority. Avoid creating markers for reads.
    if !matches!(key.try_exists(), Ok(false)) {
        claim(key)?;
    }
    Ok(())
}

pub(crate) fn worker_busy(root: &Path, worker: &Path) -> Result<bool> {
    busy(worker_key(root, worker))
}

pub(crate) fn task_busy(root: &Path, task: &str) -> Result<bool> {
    busy(task_key(root, task))
}

fn busy(key: PathBuf) -> Result<bool> {
    Ok(!matches!(key.try_exists(), Ok(false))
        && AdvisoryLock::try_acquire(&key, "checkpoint capture")?.is_none())
}

pub(super) fn check_worker(root: &Path, worker: &Path) -> Result<()> {
    available(&worker_key(root, worker))
}

pub(super) fn check(root: &Path, task: &str, worker: &Path) -> Result<()> {
    available(&task_key(root, task))?;
    check_worker(root, worker)
}

pub(in crate::session_store) fn check_identity(root: &Path, identity: &Value) -> Result<()> {
    let task = identity["task_id"]
        .as_str()
        .ok_or_else(|| error("Missing task ID"))?;
    let worker = identity["execution_root"]
        .as_str()
        .ok_or_else(|| error("Missing execution root"))?;
    check(root, task, Path::new(worker))
}

/// Bind the retained attempt even if another launch selects a different worker.
/// Kernel release also covers cancellation, process death and failed publication.
pub(super) struct Capture {
    _task: AdvisoryLock,
    workers: std::collections::BTreeMap<PathBuf, AdvisoryLock>,
}

impl Capture {
    pub(super) fn start(root: &Path, task: &str) -> Result<Self> {
        std::fs::create_dir_all(root.join(".macc/state"))
            .map_err(|e| error(format!("Cannot reserve checkpoint capture: {e}")))?;
        Ok(Self {
            _task: claim(&task_key(root, task))?,
            workers: Default::default(),
        })
    }

    pub(super) fn reserve(
        &mut self,
        root: &Path,
        db: &rusqlite::Connection,
        worker: &Path,
    ) -> Result<()> {
        lifecycle::idle(db, &worker.to_string_lossy())?;
        self.reserve_owned(root, worker)
    }

    /// The finish path verifies its own live lease before and after the scan.
    pub(super) fn reserve_owned(&mut self, root: &Path, worker: &Path) -> Result<()> {
        let key = worker_key(root, worker);
        if let std::collections::btree_map::Entry::Vacant(slot) = self.workers.entry(key) {
            let guard = claim(slot.key())?;
            slot.insert(guard);
        }
        Ok(())
    }
}
