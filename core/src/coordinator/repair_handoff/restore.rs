//! A task restore can use only the last recovery pair pinned for this linked checkout.
//! Never select a project backup, infer ownership from a filename or move HEAD.
use super::{checkout, pin_original};
use crate::coordinator::{control_plane, worktree_roles as roles};
use crate::{MaccError, ProjectPaths, Result};
use std::path::Path;
mod receipt;
pub(super) use receipt::record;
use receipt::{resolve, Backup};

#[derive(PartialEq)]
struct Plan {
    backup: Backup,
    source: String,
    target_tree: String,
    target_index: String,
    tree: String,
    index: String,
    changes: String,
}

fn inspect(paths: &ProjectPaths, id: &str) -> Result<Plan> {
    let backup = resolve(paths, id, true)?;
    let b = &backup.binding;
    let path = &b.worker;
    let source = format!("refs/macc/recovery/{}-{}", backup.content, backup.index);
    let (target_tree, target_index) = receipt::verify(&backup, &source)?;
    let tree = crate::git::worktree_content_tree(path)?;
    let index = crate::git::worktree_index_tree(path)?;
    let mut changes = String::new();
    for (layer, from, to) in [
        ("files", &tree, &target_tree),
        ("index", &index, &target_index),
    ] {
        let names = super::git(
            path,
            &["diff", "--no-renames", "--name-only", "-z", from, to],
        )?;
        for name in names.split_terminator('\0') {
            if Path::new(name).starts_with(".macc") || name == "worktree.prd.json" {
                return Err(roles::conflict(
                    "Restore would replace MACC worker metadata",
                ));
            }
            changes.push_str(&format!("  {layer} {name:?}\n"));
        }
    }
    Ok(Plan {
        backup,
        source,
        target_tree,
        target_index,
        tree,
        index,
        changes,
    })
}

/// Ask outside all locks. Re-read the authoritative assignment and exact
/// before/after trees under the phase and worker locks before replacing files.
pub fn restore_task(
    paths: &ProjectPaths,
    id: &str,
    confirm: impl FnOnce(&str) -> Result<bool>,
) -> Result<Option<String>> {
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        if std::env::var_os(name).is_some() {
            return Err(roles::conflict(format!(
                "Unset {name} before restoring a worker"
            )));
        }
    }
    let plan = inspect(paths, id)?;
    let b = &plan.backup.binding;
    let worker = &b.worker;
    if plan.changes.is_empty() {
        return Err(MaccError::Validation(
            "Worker content and index already match the backup".into(),
        ));
    }
    let preview = format!(
        "Task {} · claim {}\nWorker {} · branch {} · HEAD {}\nBackup {} (+ index)\n\
         Changes to replace, including untracked files\n{}",
        b.task,
        b.claim,
        worker.display(),
        b.branch,
        b.head,
        plan.source,
        plan.changes
    );
    if !confirm(&preview)? {
        return Ok(None);
    }
    let root = &paths.root;
    let _phase = control_plane::acquire_phase_driver(root)?;
    let _roles = roles::lock(root)?;
    if resolve(paths, id, true)? != plan.backup {
        return Err(roles::conflict("Worker binding changed after preview"));
    }
    let _lock = crate::fs_lock::AdvisoryLock::acquire(
        &worker.join(".macc/repair-handoff.lock"),
        std::time::Duration::ZERO,
        "restore retained worker",
    )?;
    if inspect(paths, id)? != plan {
        return Err(roles::conflict("Worker or backup changed after preview"));
    }
    let _capture =
        crate::session_store::checkpoints::recovery::handoff::reserve_restore(root, id, worker)?;
    let (_, _, undo) = pin_original(worker, &b.head, &plan.tree, &plan.index, false)?;
    apply(paths, &plan, &undo).map_err(|error| {
        MaccError::Validation(format!(
            "Worker restore did not complete. Previous work preserved at {undo} and {undo}-index. {error}"
        ))
    })?;
    Ok(Some(undo))
}

fn apply(paths: &ProjectPaths, plan: &Plan, undo: &str) -> Result<()> {
    let b = &plan.backup.binding;
    let worker = &b.worker;
    let recheck = || {
        if resolve(paths, &b.task, false)? != plan.backup
            || receipt::verify(&plan.backup, &plan.source)?
                != (plan.target_tree.clone(), plan.target_index.clone())
            || crate::git::worktree_index_tree(worker)? != plan.index
        {
            return Err(roles::conflict("Worker changed during restore"));
        }
        Ok(())
    };
    checkout::checkout_content(
        worker,
        &plan.tree,
        &plan.target_tree,
        &b.head,
        undo,
        recheck,
    )?;
    recheck()?;
    super::git(worker, &["read-tree", &plan.target_index])?;
    if crate::git::worktree_content_tree(worker)? != plan.target_tree
        || crate::git::worktree_index_tree(worker)? != plan.target_index
    {
        return Err(roles::conflict("Worker restore verification failed"));
    }
    Ok(())
}
