//! Reconcile a stopped task's full content with repaired source without certifying delivery.
use crate::coordinator::model::Task;
use crate::coordinator::tick_progress::recovery::{report, Step};
use crate::{MaccError, Result};
use std::path::Path;

mod advance;
pub(crate) mod checkout;
use checkout::checkout_content;
mod journal;
mod merge;
mod overlay;
mod published;
mod resolution;
pub use published::Published;

enum Preview<'a> {
    Overlay(&'a Overlay),
    Published(&'a Advance),
}
pub mod restore;
pub use advance::Advance;
pub use merge::ConflictResolver;
pub use overlay::Overlay;

pub const CANDIDATE_KEY: &str = "verified_repair_candidate";

pub const RESUME_KEY: &str = "repair_resume";

pub(crate) fn git(path: &Path, args: &[&str]) -> Result<String> {
    let out = crate::git::run_git_output_mapped(path, args, "reconcile retained task work")?;
    if !out.status.success() {
        return Err(checkout::failure(
            &out,
            "Retained task reconciliation failed",
        ));
    }
    let text = String::from_utf8(out.stdout).map_err(|e| {
        MaccError::Validation(format!(
            "Unsupported non-UTF-8 Git output during task reconciliation: {e}"
        ))
    })?;
    Ok(if args.contains(&"-z") {
        text
    } else {
        text.trim().into()
    })
}

/// Full content and original index are pinned under private refs before any checkout.
/// Conflicts are computed off-worktree: the worker remains untouched on rejection.
/// Successful reconciliation keeps the branch and leaves unfinished work uncommitted.
pub fn reconcile(root: &Path, task: &Task, reference: &str) -> Result<String> {
    let _roles = super::worktree_roles::lock(root)?;
    reconcile_inner(root, task, reference, None, None, None, |_| Ok(()))
}

/// Supported recovery used by coordinator sync, unblock and supervisor repair.
pub fn reconcile_task(root: &Path, task: &mut Task, reference: &str) -> Result<String> {
    reconcile_task_from(root, task, reference, None, None, |_| Ok(()))
}

pub(super) fn reconcile_task_from(
    root: &Path,
    task: &mut Task,
    reference: &str,
    expected_head: Option<&str>,
    published_prd: Option<&super::decisions::PublishedPrd>,
    before_checkout: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    task.require_released()?;
    let _locks = super::worktree_roles::retained_locks(root, task)?;
    super::worktree_recovery::recover_reserved(root, task)?;
    reconcile_inner(
        root,
        task,
        reference,
        expected_head,
        published_prd,
        None,
        before_checkout,
    )
}

fn reconcile_inner(
    root: &Path,
    task: &Task,
    reference: &str,
    expected_head: Option<&str>,
    published_prd: Option<&super::decisions::PublishedPrd>,
    preview: Option<Preview<'_>>,
    before_checkout: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    let (path, branch, _lock) = owned_worker(root, task)?;
    let head = git(path, &["rev-parse", "HEAD"])?;
    if expected_head.is_some_and(|expected| expected != head) {
        return Err(MaccError::Validation(
            "Candidate changed before retained task reconciliation".into(),
        ));
    }
    let reference_head = || {
        git(
            root,
            &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
        )
    };
    let target = reference_head()?;
    if let Some(prd) = published_prd {
        if head != target && prd.is_only_reference_change(root, &head, &target)? {
            return Ok(head);
        }
    }
    let tree = crate::git::worktree_content_tree(path)?;
    let index_tree = git(path, &["write-tree"])?;
    let (snapshot, index, backup) = pin_original(path, &head, &tree, &index_tree, false)?;
    if let Some(Preview::Published(plan)) = preview {
        if plan.target != target || plan.backup() != backup || plan.branch != branch {
            return Err(MaccError::Validation(
                "Published repair preview is stale. Reference, worker or index changed".into(),
            ));
        }
    }
    report(root, &task.id, Step::SnapshotPinned);
    let log = root.join(".macc/log/repair-handoff");
    std::fs::create_dir_all(&log).map_err(|source| MaccError::Io {
        path: log.display().to_string(),
        action: "archive retained task recovery".into(),
        source,
    })?;
    let record = log.join(format!("{snapshot}-{index}-{target}.json"));
    std::fs::write(
        &record,
        serde_json::to_vec_pretty(&serde_json::json!({
            "task_id": task.id, "worktree": path, "branch": branch, "original_head": head,
            "reference": target, "content_ref": backup, "index_ref": format!("{backup}-index"),
            "status": "preserved", "delivery": false
        }))
        .map_err(|e| MaccError::Validation(e.to_string()))?,
    )
    .map_err(|source| MaccError::Io {
        path: record.display().to_string(),
        action: "archive retained task recovery".into(),
        source,
    })?;
    restore::record(root, task, path, &head, &snapshot, &index)?;
    super::recovery_refs::retain_for_task(root, &task.id, &backup);
    if let Some(Preview::Overlay(overlay)) = preview {
        return overlay.install(path, reference);
    }
    if head == target {
        return Ok(target);
    }
    // A runtime-only repair has no new reference content to integrate. Keep
    // the exact implementation commit and any pending index/worktree edits.
    let reference_present = crate::git::run_git_output_mapped(
        path,
        &["merge-base", "--is-ancestor", &target, &head],
        "inspect retained reference ancestry",
    )?;
    match reference_present.status.code() {
        Some(0) => return Ok(head),
        Some(1) => {}
        _ => {
            return Err(checkout::failure(
                &reference_present,
                &format!("Cannot inspect retained reference ancestry; work preserved at {backup}"),
            ))
        }
    }
    let (base, merged, merged_index) = if let Some(Preview::Published(plan)) = preview {
        (
            plan.base.clone(),
            plan.merged.clone(),
            plan.next_index.clone(),
        )
    } else {
        let merged = merge_tree(path, &snapshot, &target, &backup)?;
        // Preserve committed worker history independently of its unfinished edits.
        let base_tree = merge_tree(path, &head, &target, &backup)?;
        let base = if git(path, &["merge-base", &head, &target])? == head {
            target.clone()
        } else {
            git(
                path,
                &[
                    "commit-tree",
                    &base_tree,
                    "-p",
                    &head,
                    "-p",
                    &target,
                    "-m",
                    "wip: reconcile prerequisite repair with retained task history",
                ],
            )?
        };
        // Keep staging independent of unfinished worker edits, including partial staging.
        let merged_index = merge_tree(path, &index, &target, &backup)?;
        (base, merged, merged_index)
    };
    report(root, &task.id, Step::MergeValidated);
    let mut _checkpoint_guard = None;
    checkout_content(path, &tree, &merged, &head, &backup, || {
        if reference_head()? != target {
            return Err(MaccError::Validation(
                "Reference changed before checkout".into(),
            ));
        }
        if git(path, &["write-tree"])? != index_tree {
            return Err(MaccError::Validation(
                "Worker index changed before checkout".into(),
            ));
        }
        if task.task_runtime.extra.contains_key("decision_wait")
            || super::phase_diagnostics::context_refresh_blocked(task)
        {
            _checkpoint_guard = crate::session_store::checkpoints::recovery::handoff::prepare(
                root,
                task,
                &base,
                &tree,
                &index_tree,
                &merged_index,
                &merged,
            )?;
        }
        before_checkout(&base)
    })?;
    report(root, &task.id, Step::CheckoutWritten);
    // Once the new HEAD is visible to replay, its checkout and index must be ready.
    if git(path, &["write-tree"])? != index_tree
        || git(path, &["branch", "--show-current"])? != branch
        || git(path, &["rev-parse", "HEAD"])? != head
    {
        return Err(MaccError::Validation(format!(
            "Worker index or content changed during checkout. Work preserved at {backup}"
        )));
    }
    git(path, &["read-tree", &merged_index])?;
    if crate::git::worktree_content_tree(path)? != merged
        || reference_head()? != target
        || git(path, &["write-tree"])? != merged_index
    {
        return Err(MaccError::Validation(format!(
            "Reconciled content changed. Work preserved at {backup}"
        )));
    }
    git(
        path,
        &["update-ref", &format!("refs/heads/{branch}"), &base, &head],
    )?;
    report(root, &task.id, Step::CheckoutPublished);
    Ok(base)
}

/// Commits are dated by HEAD so equal input layers reuse their recovery refs.
/// The snapshot and index both pin the original commit as their first parent.
fn pin_original(
    path: &Path,
    head: &str,
    tree: &str,
    index_tree: &str,
    supervisor: bool,
) -> Result<(String, String, String)> {
    let stamp = format!("{} +0000", git(path, &["log", "-1", "--format=%ct", head])?);
    let snapshot = backup_commit(
        path,
        tree,
        head,
        "wip: preserve retained task before prerequisite repair",
        &stamp,
    )?;
    let index = backup_commit(
        path,
        index_tree,
        head,
        "wip: preserve retained task index",
        &stamp,
    )?;
    let namespace = if supervisor { "supervisor/" } else { "" };
    let backup = format!("refs/macc/recovery/{namespace}{snapshot}-{index}");
    git(path, &["update-ref", &backup, &snapshot])?;
    git(path, &["update-ref", &format!("{backup}-index"), &index])?;
    if supervisor {
        git(path, &["update-ref", &format!("{backup}-head"), head])?;
    }
    Ok((snapshot, index, backup))
}

fn backup_commit(
    path: &Path,
    tree: &str,
    parent: &str,
    message: &str,
    stamp: &str,
) -> Result<String> {
    let envs = [("GIT_AUTHOR_DATE", stamp), ("GIT_COMMITTER_DATE", stamp)];
    let out = crate::git::run_git_output_with_env(
        path,
        &["commit-tree", tree, "-p", parent, "-m", message],
        &envs,
        "preserve retained task work",
    )?;
    if !out.status.success() {
        return Err(checkout::failure(
            &out,
            "Retained task reconciliation failed",
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

/// Fingerprint durable merge inputs only. Temporary checkout failures
/// are never memoized against a content fingerprint.
pub(crate) fn reconcile_inputs(root: &Path, task: &Task, reference: &str) -> Option<String> {
    let path = Path::new(task.worktree_path()?);
    let target = git(
        root,
        &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
    )
    .ok()?;
    let head = git(path, &["rev-parse", "HEAD"]).ok()?;
    let content = crate::git::worktree_content_tree(path).ok()?;
    let index = crate::git::worktree_index_tree(path).ok()?;
    Some(format!("{target}:{head}:{content}:{index}"))
}

fn merge_tree(path: &Path, local: &str, target: &str, backup: &str) -> Result<String> {
    let out = crate::git::run_git_output_mapped(
        path,
        &["merge-tree", "--write-tree", local, target],
        "merge retained task with repair",
    )?;
    if !out.status.success() {
        if out.status.code() != Some(1) {
            return Err(checkout::failure(&out, "Could not compute retained merge"));
        }
        return Err(MaccError::Validation(format!(
            "Repair conflicts with retained task; worker unchanged, original work at {backup}. Resolve the three-way conflict before unblocking: {} {}",
            String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .into())
}

fn owned_worker<'a>(
    root: &Path,
    task: &'a Task,
) -> Result<(&'a Path, &'a str, crate::fs_lock::AdvisoryLock)> {
    let path = task.worktree_path().map(Path::new).ok_or_else(|| {
        MaccError::Validation(format!("Task {} has no retained worktree", task.id))
    })?;
    let branch = task
        .branch()
        .ok_or_else(|| MaccError::Validation("Retained task has no branch".into()))?;
    let canonical = std::fs::canonicalize(path).map_err(|source| MaccError::Io {
        path: path.display().to_string(),
        action: "locate retained task".into(),
        source,
    })?;
    let pool =
        std::fs::canonicalize(root.join(".macc/worktree")).map_err(|source| MaccError::Io {
            path: root.display().to_string(),
            action: "locate worker pool".into(),
            source,
        })?;
    if canonical.parent() != Some(pool.as_path())
        || crate::git::git_common_dir(path)?
            .canonicalize()
            .map_err(crate::persistent::error)?
            != crate::git::git_common_dir(root)?
                .canonicalize()
                .map_err(crate::persistent::error)?
        || git(path, &["branch", "--show-current"])? != branch
        || super::worktree_roles::reserved(path)
    {
        return Err(super::worktree_roles::conflict(format!("Retained worktree ownership changed; task={} claim={} path={} expected_branch={} actual_branch={}; refusing reconciliation; recover ownership before retrying",task.id,task.task_runtime.claim_id.as_deref().unwrap_or("-"),path.display(),branch,git(path,&["rev-parse","--abbrev-ref","HEAD"])?)));
    }
    if task
        .task_runtime
        .pid
        .is_some_and(crate::coordinator::helpers::is_pid_running)
    {
        return Err(MaccError::Validation(
            "Retained worker is still running; reconciliation deferred".into(),
        ));
    }
    let _lock = crate::fs_lock::AdvisoryLock::acquire(
        &path.join(".macc/repair-handoff.lock"),
        std::time::Duration::ZERO,
        "retained task reconciliation",
    )?;
    checkout::available(path, branch)?;
    Ok((path, branch, _lock))
}

#[cfg(test)]
#[path = "repair_handoff_tests.rs"]
mod tests;
