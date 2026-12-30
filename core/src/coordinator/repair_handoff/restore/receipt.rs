//! Restore authority comes from this checkout's handoff, its live registry
//! assignment and both immutable Git objects.
use super::{
    super::{checkout, git, Task},
    roles, MaccError, ProjectPaths, Result,
};
use crate::{
    coordinator::{worker_activity, WorkflowState},
    persistent,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const RECEIPT: &str = "macc-retained-backup.json";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Binding {
    pub(super) task: String,
    pub(super) claim: String,
    pub(super) worker: PathBuf,
    pub(super) branch: String,
    pub(super) head: String,
    pub(super) git_dir: PathBuf,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Backup {
    pub(super) binding: Binding,
    pub(super) content: String,
    pub(super) index: String,
}

fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(persistent::error)
}

fn binding(root: &Path, task: &Task, path: &Path, head: &str) -> Result<Binding> {
    let claim = task
        .task_runtime
        .claim_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| roles::conflict("Task has no current claim"))?;
    let branch = task
        .branch()
        .ok_or_else(|| roles::conflict("Task has no branch"))?;
    let worker = canonical(path)?;
    let common = canonical(&crate::git::git_common_dir(root)?)?;
    let git_dir = canonical(Path::new(&git(path, &["rev-parse", "--absolute-git-dir"])?))?;
    let backlink = std::fs::read_to_string(git_dir.join("gitdir")).map_err(persistent::error)?;
    if worker == canonical(root)?
        || git_dir.parent() != Some(common.join("worktrees").as_path())
        || canonical(&crate::git::git_common_dir(path)?)? != common
        || !worker
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
        || canonical(&git_dir.join(backlink.trim()))? != worker.join(".git")
        || canonical(Path::new(&git(path, &["rev-parse", "--show-toplevel"])?))? != worker
        || git(path, &["branch", "--show-current"])? != branch
        || git(path, &["rev-parse", "HEAD"])? != head
    {
        return Err(roles::conflict("Worker checkout identity changed"));
    }
    Ok(Binding {
        task: task.id.clone(),
        claim: claim.into(),
        worker,
        branch: branch.into(),
        head: head.into(),
        git_dir,
    })
}

/// Git removes this receipt with the linked worktree. A recreated slot cannot
/// inherit an older slot's restore authority through its name or branch.
pub(in crate::coordinator::repair_handoff) fn record(
    root: &Path,
    task: &Task,
    path: &Path,
    head: &str,
    content: &str,
    index: &str,
) -> Result<()> {
    if task
        .task_runtime
        .claim_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Ok(());
    }
    let backup = Backup {
        binding: binding(root, task, path, head)?,
        content: content.into(),
        index: index.into(),
    };
    let receipt = backup.binding.git_dir.join(RECEIPT);
    persistent::no_symlink(&receipt)?;
    crate::atomic_write(
        &ProjectPaths::from_root(root),
        &receipt,
        &serde_json::to_vec(&backup).map_err(persistent::error)?,
    )
}

pub(super) fn resolve(paths: &ProjectPaths, id: &str, check_resources: bool) -> Result<Backup> {
    let root = &paths.root;
    let config = crate::load_canonical_config(&paths.config_path)?;
    let registry = crate::ops_motif::load_task_registry(paths, &config)?;
    let task = registry
        .find_task(id)
        .ok_or_else(|| MaccError::Validation(format!("Unknown task '{id}'")))?;
    let path = Path::new(
        task.worktree_path()
            .ok_or_else(|| roles::conflict("Task has no assigned worktree"))?,
    );
    if task.workflow_state() != Some(WorkflowState::Blocked)
        || task.manual_review_held()
        || !worker_activity::idle(task)
        || !path.is_absolute()
        || !roles::performer(root, path)
        || registry.tasks.iter().any(|other| {
            !std::ptr::eq(other, task)
                && (other.id == id
                    || other.branch() == task.branch()
                    || other
                        .worktree_path()
                        .is_some_and(|p| roles::same_path(Path::new(p), path)))
        })
    {
        return Err(roles::conflict(format!(
            "Restore requires an idle blocked task with an exclusive worker: {id}"
        )));
    }
    crate::session_store::checkpoints::recovery::check_worker(
        root,
        &registry,
        id,
        path,
        task.branch()
            .ok_or_else(|| roles::conflict("Missing worker branch"))?,
    )?;
    if check_resources {
        worker_activity::ensure_available(root, &registry, task)?;
    }
    let current = binding(root, task, path, &git(path, &["rev-parse", "HEAD"])?)?;
    checkout::available(path, &current.branch)?;
    for marker in ["CHERRY_PICK_HEAD", "REVERT_HEAD", "sequencer"] {
        if current
            .git_dir
            .join(marker)
            .try_exists()
            .map_err(persistent::error)?
        {
            return Err(roles::conflict(format!(
                "Pending Git operation on worker: {marker}"
            )));
        }
    }
    let receipt = current.git_dir.join(RECEIPT);
    if !receipt.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(roles::conflict(format!(
            "No claim-bound worker backup for {id}. Project backups cannot restore a task."
        )));
    }
    let backup: Backup =
        serde_json::from_slice(&std::fs::read(receipt).map_err(persistent::error)?)
            .map_err(persistent::error)?;
    if backup.binding != current {
        return Err(roles::conflict(
            "Task, claim, worker, branch or HEAD differs from the backup",
        ));
    }
    Ok(backup)
}

pub(super) fn verify(backup: &Backup, source: &str) -> Result<(String, String)> {
    let b = &backup.binding;
    let path = &b.worker;
    let verify = |name: &str, oid: &str| -> Result<String> {
        if oid.len() != b.head.len()
            || !oid.bytes().all(|c| c.is_ascii_hexdigit())
            || git(path, &["show-ref", "--verify", "--hash", name])? != oid
            || git(path, &["rev-list", "--parents", "-1", oid])? != format!("{oid} {}", b.head)
        {
            return Err(roles::conflict(
                "Worker backup reference or parent mismatch",
            ));
        }
        git(path, &["rev-parse", &format!("{oid}^{{tree}}")])
    };
    Ok((
        verify(source, &backup.content)?,
        verify(&format!("{source}-index"), &backup.index)?,
    ))
}
