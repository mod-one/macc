//! Dedicated integration worktree used for all coordinator branch merges.
//!
//! # Why this exists
//!
//! The coordinator used to integrate task branches by running `git checkout
//! <base>` directly in the operator's primary working tree and merging there.
//! That had three operator-visible consequences:
//!
//! * it silently moved the operator's HEAD to the base branch mid-session;
//! * any uncommitted work made the pre-merge cleanliness check fail, so *every*
//!   merge blocked with a reason that never mentioned the dirty tree;
//! * a conflicted merge left `MERGE_HEAD` and conflict markers in the
//!   operator's checkout.
//!
//! Merges happen in the primary checkout's `.macc/worktree/integration`,
//! detached at the reference branch tip. Shared authority/locks are under
//! `.macc/persistent`; local Git exclusions protect technical state even
//! before Apply writes the project visibility policy.
//!
//! # Publishing
//!
//! A merge produces a commit on the integration worktree's detached HEAD; that
//! commit still has to reach `refs/heads/<base>`. Which mechanism is safe
//! depends on whether a working tree currently has the base branch checked out:
//!
//! * **Nobody has it checked out** — compare-and-swap the ref with
//!   `git update-ref <ref> <new> <old>`. The `<old>` argument makes this atomic:
//!   git rejects the update if the branch moved under us.
//! * **A working tree has it checked out** — fast-forward *that* worktree with
//!   `git merge --ff-only <new>`. This advances the ref and the checkout
//!   together. Moving the ref behind a live checkout's back is what we must not
//!   do: HEAD would jump forward while the files stayed behind, and every
//!   merged change would show up as an uncommitted deletion.
//!
//! In the second case git itself decides whether the operation is safe. It
//! fast-forwards when the operator's uncommitted changes don't collide with the
//! merge, and refuses — touching nothing — when they do. That is a strictly
//! finer-grained check than the old "is the tree clean at all" precondition, so
//! ordinary WIP no longer blocks unrelated merges.
//!
//! # Exclusion
//!
//! A [`crate::fs_lock::AdvisoryLock`] serialises integration against other
//! `macc` processes. It is kernel-backed, so it is released automatically when
//! the holder dies and a killed coordinator cannot wedge merges permanently.

use crate::fs_lock::AdvisoryLock;
use crate::{git, MaccError, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Lock file name within the shared persistent directory.
const LOCK_NAME: &str = "integration.lock";
/// How long to wait for another process to finish integrating before giving up.
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
/// Delay between lock acquisition attempts.
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Result of publishing the integration worktree's HEAD to the base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The base branch now points at the integrated commit.
    Published {
        new_sha: String,
    },
    /// The merge produced no new commit (base already contained the branch).
    UpToDate,
    PrivateAdditions(Vec<String>),
    /// A working tree has the base branch checked out and git refused to
    /// fast-forward it because the operator's uncommitted changes overlap the
    /// merged files. Nothing was modified.
    BlockedByCheckout {
        worktree: PathBuf,
        git_output: String,
    },
    /// The base branch moved while we were integrating, so the merge result is
    /// stale. The caller should retry from the new tip.
    BaseMoved {
        expected_sha: String,
    },
}

/// A private worktree, detached at the base branch tip, in which the
/// coordinator performs merges without touching any operator checkout.
pub struct IntegrationWorktree {
    repo_root: PathBuf,
    path: PathBuf,
    base: String,
    base_sha: String,
    _lock: AdvisoryLock,
}

impl IntegrationWorktree {
    /// Serialize receipt recovery with publication without touching the scratch worktree.
    pub(super) fn lock(repo_root: &Path) -> Result<AdvisoryLock> {
        let integration_dir = crate::persistent::prepare(repo_root)?;
        std::fs::create_dir_all(&integration_dir).map_err(|e| MaccError::Io {
            path: integration_dir.to_string_lossy().into(),
            action: "create integration directory".into(),
            source: e,
        })?;

        AdvisoryLock::acquire_with_retry(
            &integration_dir.join(LOCK_NAME),
            LOCK_TIMEOUT,
            LOCK_RETRY_DELAY,
            "integration worktree",
        )
    }

    /// Take the integration lock and prepare a worktree detached at the current
    /// tip of `base`.
    ///
    /// Any state left by a previous merge (conflicts, stray files, an
    /// in-progress merge) is discarded — the worktree is scratch space owned
    /// entirely by the coordinator.
    pub fn acquire(repo_root: &Path, base: &str) -> Result<Self> {
        let lock = Self::lock(repo_root)?;
        let _role_lock = super::worktree_roles::lock(repo_root)?;
        let path = crate::persistent::integration_path(repo_root)?;
        std::fs::create_dir_all(path.parent().unwrap()).map_err(crate::persistent::error)?;

        let base_sha = git::LocalBranchTip::resolve(repo_root, base)?.sha;
        super::worktree_roles::validate_scratch(repo_root, &path, &base_sha)?;
        // Drop registrations for worktree directories that no longer exist, so
        // a manually deleted integration dir can be recreated.
        let _ = git::worktree_prune(repo_root);

        if path.join(".git").exists() {
            if git::git_common_dir(&path)?
                .canonicalize()
                .map_err(crate::persistent::error)?
                != git::git_common_dir(repo_root)?
                    .canonicalize()
                    .map_err(crate::persistent::error)?
            {
                return Err(crate::persistent::error(
                    "Integration slot belongs to another Git repository; no cleanup was performed",
                ));
            }
            // Reuse: discard whatever the previous merge left behind.
            let _ = git::merge_abort(&path);
            git::checkout_detach_force(&path, &base_sha)?;
            let _ = git::clean_untracked(&path);
        } else {
            if path.exists() {
                std::fs::remove_dir(&path).map_err(|e| MaccError::Io {
                    path: path.to_string_lossy().into(),
                    action: "remove stale integration worktree directory".into(),
                    source: e,
                })?;
            }
            git::worktree_add_detached(repo_root, &path, &base_sha)?;
        }
        super::worktree_roles::record_scratch(repo_root, &path)?;

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            path,
            base: base.to_string(),
            base_sha,
            _lock: lock,
        })
    }

    /// Path of the integration worktree. All merge commands must run here.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The base branch being integrated into.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The base branch tip observed when the worktree was acquired.
    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    /// Publish the integration worktree's current HEAD to the base branch.
    ///
    /// See the module docs for why the mechanism depends on whether a working
    /// tree holds the base branch.
    pub fn publish(&self, source_branch: &str) -> Result<PublishOutcome> {
        self.publish_checked(source_branch, |_| Ok(()))
    }

    /// Check the exact commit that will be passed to Git, without resolving
    /// the scratch HEAD a second time after validation.
    pub(super) fn publish_checked(
        &self,
        source_branch: &str,
        verify: impl FnOnce(&str) -> Result<()>,
    ) -> Result<PublishOutcome> {
        let _roles = super::worktree_roles::lock(&self.repo_root)?;
        super::worktree_roles::validate_scratch(&self.repo_root, &self.path, &self.base_sha)?;
        let new_sha = git::head_commit(&self.path)?;
        let sources = git::worktrees_for_branch(&self.repo_root, source_branch)?;
        verify(&new_sha)?;
        publish_commit(
            &self.repo_root,
            &self.base,
            &new_sha,
            &self.base_sha,
            &sources,
        )
    }

    /// Abort any in-progress merge and return the worktree to the base tip.
    pub fn reset(&self) -> Result<()> {
        let _roles = super::worktree_roles::lock(&self.repo_root)?;
        super::worktree_roles::validate_scratch(&self.repo_root, &self.path, &self.base_sha)?;
        let _ = git::merge_abort(&self.path);
        git::checkout_detach_force(&self.path, &self.base_sha)?;
        let _ = git::clean_untracked(&self.path);
        Ok(())
    }

    /// Whether a merge is currently in progress in the integration worktree.
    pub fn merge_in_progress(&self) -> bool {
        git::rev_parse_verify(&self.path, "MERGE_HEAD").unwrap_or(false)
    }
}

impl PublishOutcome {
    /// Render a `failure:local_merge`-style detail suffix for the outcomes that
    /// represent a failure to publish.
    pub fn failure_detail(&self) -> Option<String> {
        match self {
            PublishOutcome::Published { .. } | PublishOutcome::UpToDate => None,
            PublishOutcome::PrivateAdditions(paths) => Some(format!(
                "step=publish reason=generated_task_files paths={paths:?}"
            )),
            PublishOutcome::BlockedByCheckout {
                worktree,
                git_output,
            } => Some(format!(
                "step=publish reason=base_checked_out_dirty worktree=\"{}\" git_output=\"{}\"",
                worktree.display(),
                git_output.replace('"', "'").replace('\n', " ")
            )),
            PublishOutcome::BaseMoved { expected_sha } => Some(format!(
                "step=publish reason=base_moved expected={}",
                expected_sha
            )),
        }
    }
}

/// Publish `new_sha` to branch `base`, which was at `base_sha` when the commit
/// was built on top of it.
///
/// Shared by the coordinator's merges and the supervisor's repairs so both
/// reach the reference branch the same way. See the module docs for why the
/// mechanism depends on whether a working tree holds the base branch.
pub fn publish_commit(
    repo_root: &Path,
    base: &str,
    new_sha: &str,
    base_sha: &str,
    sources: &[PathBuf],
) -> Result<PublishOutcome> {
    if new_sha == base_sha {
        return Ok(PublishOutcome::UpToDate);
    }
    let paths = git::private_additions(repo_root, sources, base_sha, new_sha)?;
    if !paths.is_empty() {
        return Ok(PublishOutcome::PrivateAdditions(paths));
    }
    let new_sha = new_sha.to_string();

    let holders = git::worktrees_for_branch(repo_root, base)?;
    let Some(holder) = holders.into_iter().next() else {
        // Nobody has the branch checked out: atomic compare-and-swap.
        if git::update_branch_ref_checked(repo_root, base, &new_sha, base_sha)? {
            return Ok(PublishOutcome::Published { new_sha });
        }
        return Ok(PublishOutcome::BaseMoved {
            expected_sha: base_sha.to_string(),
        });
    };

    // The branch is checked out somewhere. If it already moved past the tip
    // we integrated from, our result is stale — retry rather than merge a
    // divergent history into the operator's checkout.
    let holder_head = git::head_commit(&holder)?;
    if holder_head != base_sha {
        return Ok(PublishOutcome::BaseMoved {
            expected_sha: base_sha.to_string(),
        });
    }

    // Fast-forward the holding worktree. Git advances the ref and the files
    // together, and refuses outright if that would clobber local changes.
    let output = git::run_git_output_mapped(
        &holder,
        &["merge", "--ff-only", "--no-overwrite-ignore", &new_sha],
        "fast-forward base worktree to integrated commit",
    )?;
    if output.status.success() {
        return Ok(PublishOutcome::Published { new_sha });
    }
    Ok(PublishOutcome::BlockedByCheckout {
        worktree: holder,
        git_output: format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .trim()
        .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn make_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        run_git(repo, &["init", "-q", "-b", "main", "."]);
        run_git(repo, &["config", "user.email", "test@example.com"]);
        run_git(repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("base.txt"), "base\n").expect("write");
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-qm", "init"]);
        dir
    }

    /// Create `branch` off main adding `file`, and return to main.
    fn add_task_branch(repo: &Path, branch: &str, file: &str, contents: &str) {
        run_git(repo, &["checkout", "-q", "-b", branch]);
        std::fs::write(repo.join(file), contents).expect("write");
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-qm", "task work"]);
        run_git(repo, &["checkout", "-q", "main"]);
    }

    #[test]
    fn integration_starts_from_the_local_base_even_with_a_shadowing_tag() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "other", "unpublished", "tag only");
        run_git(repo, &["tag", "main", "other"]);
        let wt = IntegrationWorktree::acquire(repo, "main").unwrap();
        assert_eq!(wt.base_sha(), git::head_commit(repo).unwrap());
        assert!(!wt.path().join("unpublished").exists());
    }

    #[test]
    fn integration_worktree_lives_outside_every_checkout() {
        let dir = make_repo();
        let repo = dir.path();
        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");

        assert!(wt.path().join(".git").exists(), "worktree should exist");
        assert!(
            git::status_porcelain(repo)
                .expect("status")
                .trim()
                .is_empty(),
            "integration worktree must not dirty the primary checkout"
        );
    }

    #[test]
    fn merge_publishes_into_checked_out_base_and_leaves_head_on_base() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "work.txt", "work\n");

        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        run_git(wt.path(), &["merge", "--no-ff", "-m", "merge", "task/x"]);
        let outcome = wt.publish("task/x").expect("publish");

        assert!(matches!(outcome, PublishOutcome::Published { .. }));
        assert_eq!(
            git::current_branch(repo).expect("branch"),
            "main",
            "operator checkout must stay on its own branch"
        );
        assert!(
            repo.join("work.txt").exists(),
            "base worktree fast-forwarded"
        );
    }

    #[test]
    fn merge_publishes_when_base_is_not_checked_out_anywhere() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "work.txt", "work\n");
        // Operator moves off main entirely.
        run_git(repo, &["checkout", "-q", "-b", "operator/side"]);

        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        run_git(wt.path(), &["merge", "--no-ff", "-m", "merge", "task/x"]);
        let outcome = wt.publish("task/x").expect("publish");

        match outcome {
            PublishOutcome::Published { new_sha } => {
                assert_eq!(git::resolve_ref(repo, "main").expect("main"), new_sha);
            }
            other => panic!("expected Published, got {:?}", other),
        }
        assert_eq!(
            git::current_branch(repo).expect("branch"),
            "operator/side",
            "operator checkout must be untouched"
        );
        assert!(
            !repo.join("work.txt").exists(),
            "operator's unrelated branch must not gain merged files"
        );
    }

    #[test]
    fn uncommitted_operator_work_does_not_block_unrelated_merges() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "work.txt", "work\n");
        // Operator has WIP on a file the merge never touches.
        std::fs::write(repo.join("base.txt"), "operator wip\n").expect("write");

        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        run_git(wt.path(), &["merge", "--no-ff", "-m", "merge", "task/x"]);
        let outcome = wt.publish("task/x").expect("publish");

        assert!(
            matches!(outcome, PublishOutcome::Published { .. }),
            "unrelated WIP must not block the merge, got {:?}",
            outcome
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("base.txt")).expect("read"),
            "operator wip\n",
            "operator WIP must be preserved"
        );
    }

    #[test]
    fn overlapping_operator_work_blocks_publish_without_mutating_anything() {
        let dir = make_repo();
        let repo = dir.path();
        // Task branch edits the same file the operator is editing.
        add_task_branch(repo, "task/x", "base.txt", "task side\n");
        std::fs::write(repo.join("base.txt"), "operator wip\n").expect("write");
        let main_before = git::resolve_ref(repo, "main").expect("main");

        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        run_git(wt.path(), &["merge", "--no-ff", "-m", "merge", "task/x"]);
        let outcome = wt.publish("task/x").expect("publish");

        match outcome {
            PublishOutcome::BlockedByCheckout { .. } => {}
            other => panic!("expected BlockedByCheckout, got {:?}", other),
        }
        assert_eq!(
            git::resolve_ref(repo, "main").expect("main"),
            main_before,
            "base ref must not move when publish is blocked"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("base.txt")).expect("read"),
            "operator wip\n",
            "operator WIP must survive a blocked publish"
        );
        assert!(
            outcome
                .failure_detail()
                .unwrap()
                .contains("base_checked_out_dirty"),
            "failure detail should name the real cause"
        );
    }

    #[test]
    fn ignored_user_file_survives_publication_without_creation_evidence() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "settings", "candidate");
        std::fs::write(repo.join(".git/info/exclude"), "/settings\n").unwrap();
        std::fs::write(repo.join("settings"), "personal").unwrap();
        let before = git::head_commit(repo).unwrap();
        let wt = IntegrationWorktree::acquire(repo, "main").unwrap();
        run_git(wt.path(), &["merge", "--ff-only", "task/x"]);
        assert!(matches!(
            wt.publish("task/x").unwrap(),
            PublishOutcome::BlockedByCheckout { .. }
        ));
        assert_eq!(git::head_commit(repo).unwrap(), before);
        assert_eq!(std::fs::read(repo.join("settings")).unwrap(), b"personal");
    }

    #[test]
    fn publish_detects_base_moving_underneath() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "work.txt", "work\n");
        run_git(repo, &["checkout", "-q", "-b", "operator/side"]);

        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        run_git(wt.path(), &["merge", "--no-ff", "-m", "merge", "task/x"]);

        // Someone else advances main after we integrated.
        add_task_branch(repo, "task/y", "other.txt", "other\n");
        run_git(repo, &["checkout", "-q", "main"]);
        run_git(repo, &["merge", "--no-ff", "-m", "other merge", "task/y"]);
        run_git(repo, &["checkout", "-q", "operator/side"]);

        assert!(matches!(
            wt.publish("task/x").expect("publish"),
            PublishOutcome::BaseMoved { .. }
        ));
    }

    #[test]
    fn acquire_discards_state_left_by_a_previous_conflicted_merge() {
        let dir = make_repo();
        let repo = dir.path();
        add_task_branch(repo, "task/x", "base.txt", "task side\n");
        run_git(repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("base.txt"), "main side\n").expect("write");
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-qm", "main side"]);

        {
            let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
            // Leave a conflicted merge and a stray file behind.
            let _ = Command::new("git")
                .args(["merge", "--no-ff", "task/x"])
                .current_dir(wt.path())
                .output()
                .expect("merge");
            assert!(wt.merge_in_progress(), "expected a conflicted merge");
            std::fs::write(wt.path().join("stray.txt"), "junk").expect("write");
        }

        let wt = IntegrationWorktree::acquire(repo, "main").expect("re-acquire");
        assert!(!wt.merge_in_progress(), "stale merge must be aborted");
        assert!(
            !wt.path().join("stray.txt").exists(),
            "stray untracked files must be cleaned"
        );
        assert!(git::status_porcelain(wt.path())
            .expect("status")
            .trim()
            .is_empty());
    }

    #[test]
    fn up_to_date_merge_reports_no_publish() {
        let dir = make_repo();
        let repo = dir.path();
        let wt = IntegrationWorktree::acquire(repo, "main").expect("acquire");
        assert_eq!(
            wt.publish("task/x").expect("publish"),
            PublishOutcome::UpToDate
        );
    }
}
