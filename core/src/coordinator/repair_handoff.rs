//! Reconcile a stopped task's full content with repaired source without certifying delivery.
use crate::coordinator::model::Task;
use crate::{MaccError, Result};
use std::path::Path;

mod advance;
mod merge;
mod overlay;
pub use advance::Advance;
pub use merge::ConflictResolver;
pub use overlay::Overlay;

pub const CANDIDATE_KEY: &str = "verified_repair_candidate";

pub const RESUME_KEY: &str = "repair_resume";

pub(super) fn git(path: &Path, args: &[&str]) -> Result<String> {
    let out = crate::git::run_git_output_mapped(path, args, "reconcile retained task work")?;
    if !out.status.success() {
        return Err(MaccError::Validation(format!(
            "Retained task reconciliation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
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
    overlay: Option<&Overlay>,
    before_checkout: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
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
    let head = git(path, &["rev-parse", "HEAD"])?;
    if expected_head.is_some_and(|expected| expected != head) {
        return Err(MaccError::Validation(
            "Candidate changed before retained task reconciliation".into(),
        ));
    }
    let target = git(
        root,
        &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
    )?;
    if let Some(prd) = published_prd {
        if head != target && prd.is_only_reference_change(root, &head, &target)? {
            return Ok(head);
        }
    }
    let tree = crate::git::worktree_content_tree(path)?;
    let index_tree = git(path, &["write-tree"])?;
    let (snapshot, index, backup) = pin_original(path, &head, &tree, &index_tree, false)?;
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
    super::recovery_refs::retain_for_task(root, &task.id, &backup);
    if let Some(overlay) = overlay {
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
            return Err(MaccError::Validation(format!(
                "Cannot inspect retained reference ancestry; work preserved at {backup}: {}",
                String::from_utf8_lossy(&reference_present.stderr)
            )))
        }
    }
    let merged = merge_tree(path, &snapshot, &target, &backup)?;
    // Preserve committed worker history independently of its unfinished edits.
    let base_tree = merge_tree(path, &head, &target, &backup)?;
    let base = if git(path, &["rev-parse", &format!("{target}^{{tree}}")])? == base_tree {
        // A merge commit still retains divergent committed worker ancestry.
        let ancestor = crate::git::run_git_output_mapped(
            path,
            &["merge-base", "--is-ancestor", &head, &target],
            "inspect repair ancestry",
        )?;
        if ancestor.status.success() {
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
        }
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
    checkout_content(path, &tree, &merged, &head, &backup, || {
        before_checkout(&base)
    })?;
    // Once the new HEAD is visible to replay, its checkout and index must be ready.
    git(path, &["read-tree", &base])?;
    git(
        path,
        &["update-ref", &format!("refs/heads/{branch}"), &base, &head],
    )?;
    Ok(base)
}

fn checkout_content(
    path: &Path,
    tree: &str,
    merged: &str,
    head: &str,
    backup: &str,
    before_checkout: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Ignored local files are not in the snapshot; never overwrite one with a repair.
    let ignored = git(
        path,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ],
    )?;
    let changed = git(
        path,
        &["diff", "--name-only", "--no-renames", "-z", tree, merged],
    )?;
    if ignored.split('\0').filter(|p| !p.is_empty()).any(|p| {
        changed
            .split('\0')
            .filter(|p| !p.is_empty())
            .any(|c| c == p || c.starts_with(&format!("{p}/")) || p.starts_with(&format!("{c}/")))
    }) {
        return Err(MaccError::Validation(format!(
            "Repair overlaps ignored local files; work preserved at {backup}"
        )));
    }
    if git(path, &["rev-parse", "HEAD"])? != head
        || crate::git::worktree_content_tree(path)? != tree
    {
        return Err(MaccError::Validation(format!(
            "Worker changed during reconciliation; work preserved at {backup}"
        )));
    }
    // Two-tree checkout through a private index preserves untracked additions in
    // the snapshot. Git refuses changed files; no reset/clean or forced checkout.
    let scratch = path.join(".macc/repair-checkout-index");
    let env_path = scratch.to_string_lossy();
    let env = [("GIT_INDEX_FILE", env_path.as_ref())];
    let apply = |args: &[&str]| -> Result<()> {
        let out =
            crate::git::run_git_output_with_env(path, args, &env, "apply reconciled task content")?;
        if !out.status.success() {
            return Err(MaccError::Validation(format!(
                "Task reconciliation checkout refused; original work pinned at {backup}: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        Ok(())
    };
    // Publish any restart data while the original candidate is still intact.
    before_checkout()?;
    let applied = apply(&["read-tree", tree])
        .and_then(|_| apply(&["update-index", "--refresh"]))
        .and_then(|_| apply(&["read-tree", "-m", "-u", tree, merged]));
    let _ = std::fs::remove_file(&scratch);
    applied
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
        return Err(MaccError::Validation(format!(
            "Retained task reconciliation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

/// Everything a reconciliation attempt depends on: reference tip, worker
/// HEAD, full worktree content and index. Equal inputs mean an earlier
/// failure would repeat exactly, so it must not be retried automatically.
pub(crate) fn reconcile_inputs(root: &Path, task: &Task, reference: &str) -> Option<String> {
    let path = Path::new(task.worktree_path()?);
    let target = git(
        root,
        &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
    )
    .ok()?;
    let head = git(path, &["rev-parse", "HEAD"]).ok()?;
    let content = crate::git::worktree_content_tree(path).ok()?;
    let index = git(path, &["write-tree"]).ok()?;
    Some(format!("{target}:{head}:{content}:{index}"))
}

fn merge_tree(path: &Path, local: &str, target: &str, backup: &str) -> Result<String> {
    let out = crate::git::run_git_output_mapped(
        path,
        &["merge-tree", "--write-tree", local, target],
        "merge retained task with repair",
    )?;
    if !out.status.success() {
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

#[cfg(test)]
#[path = "repair_handoff_tests.rs"]
mod tests;
