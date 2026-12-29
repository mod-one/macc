//! A temporary checkout failure is a resource wait, not a merge verdict.
use super::{git, MaccError, Path, Result};
use std::process::Output;

const DEFERRED: &str = "retained_checkout_deferred";

pub(crate) fn deferred(reason: &str) -> MaccError {
    MaccError::Coordinator {
        code: DEFERRED,
        message: format!(
            "{} Retained checkout deferred: {reason}. Work preserved. Retry on the next sync.",
            crate::prd_queue::reporting::RESOURCE_WAIT
        ),
    }
}

pub(crate) fn temporary(error: &MaccError) -> bool {
    match error {
        MaccError::Coordinator { code: DEFERRED, .. } => true,
        MaccError::Io { action, source, .. }
            if action.contains("retained")
                || action.contains("git")
                || action.contains("worktree role")
                || action.contains("integration ownership") =>
        {
            matches!(
                source.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
            )
        }
        MaccError::Git { message, .. } => lock_contention(message),
        _ => false,
    }
}

fn lock_contention(detail: &str) -> bool {
    detail.contains(".lock")
        && (detail.contains("File exists") || detail.contains("Another git process"))
}

/// Old coordinators memoized these failures as deterministic E901 conflicts.
pub(crate) fn legacy_wait(detail: &str) -> bool {
    detail.contains(DEFERRED)
        || (detail.contains("repair-checkout-index.lock") && detail.contains("Unable to create"))
        || (lock_contention(detail)
            && (detail.contains("Retained task reconciliation failed")
                || detail.contains("Task reconciliation checkout refused")))
}

pub(super) fn failure(out: &Output, action: &str) -> MaccError {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detail = format!("{action} ({}): {}", out.status, stderr.trim());
    if matches!(out.status.code(), None | Some(130 | 137 | 143)) || lock_contention(&stderr) {
        deferred(&detail)
    } else {
        MaccError::Validation(detail)
    }
}

/// Only preflight a known checkout. Missing assignments and ownership
/// failures are diagnosed by the regular reconciliation path.
pub(crate) fn busy(task: &super::Task) -> Option<MaccError> {
    available(Path::new(task.worktree_path()?), task.branch()?)
        .err()
        .filter(temporary)
}

/// Inspect the common branch lock and worktree-specific locks without touching them.
/// Git still arbitrates a race after this preflight.
pub(crate) fn available(path: &Path, branch: &str) -> Result<()> {
    let locks = git(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index.lock",
            "--git-path",
            "HEAD.lock",
            "--git-path",
            &format!("refs/heads/{branch}.lock"),
        ],
    )?;
    for lock in locks.lines() {
        match std::fs::symlink_metadata(lock) {
            Ok(_) => return Err(deferred(&format!("Git lock present at {lock}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(crate::persistent::error(e)),
        }
    }
    Ok(())
}

/// Keep the scratch index outside the worktree even when .macc is not ignored.
/// Never delete a lock or recursively delete an operation directory.
pub(super) struct PrivateIndex(std::path::PathBuf);

impl PrivateIndex {
    pub(super) fn new(path: &Path) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("macc-repair-checkout-")
            .tempdir_in(git(path, &["rev-parse", "--absolute-git-dir"])?)
            .map_err(crate::persistent::error)?
            .keep();
        Ok(Self(directory))
    }

    pub(super) fn run(&self, path: &Path, args: &[&str]) -> Result<String> {
        let scratch = self.0.join("index");
        let out = crate::git::run_git_output_with_env(
            path,
            args,
            &[("GIT_INDEX_FILE", &scratch.to_string_lossy())],
            "run git with retained private index",
        )?;
        if !out.status.success() {
            return Err(failure(&out, "Task reconciliation checkout refused"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(self.0.join("index.lock"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            let _ = std::fs::remove_file(self.0.join("index"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }
}

/// A newly tracked file may still be ignored by the old real index until
/// publication. Seed a private index from the intended tree in that interval.
pub(crate) fn observed(path: &Path, expected: &str) -> Result<String> {
    let index = PrivateIndex::new(path)?;
    index.run(path, &["read-tree", expected])?;
    index.run(path, &["add", "--all"])?;
    index.run(path, &["write-tree"])
}

pub(crate) fn checkout_content(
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
        || (crate::git::worktree_content_tree(path)? != tree && observed(path, tree)? != tree)
    {
        return Err(MaccError::Validation(format!(
            "Worker changed during reconciliation; work preserved at {backup}"
        )));
    }
    // Two-tree checkout through a private index preserves untracked additions in
    // the snapshot. Git refuses changed files; no reset/clean or forced checkout.
    // A killed Git command may leave its private index.lock behind. Never
    // reuse another operation's scratch path or remove a live Git lock.
    available(path, &git(path, &["branch", "--show-current"])?)?;
    let index = PrivateIndex::new(path)?;
    before_checkout()?;
    index.run(path, &["read-tree", tree])?;
    index.run(path, &["update-index", "--refresh"])?;
    index.run(path, &["read-tree", "-m", "-u", tree, merged])?;
    Ok(())
}
