//! A supervisor patch for a retained worker is unfinished work, never a publication.
use super::*;

pub struct Overlay {
    revision: String,
    head: String,
    index: String,
    original: String,
    snapshot: String,
    merged: String,
}

impl Overlay {
    /// Build immutable Git objects without modifying either branch or index.
    pub fn preview(task: &Task, supervisor: &Path) -> Result<Self> {
        let path = Path::new(
            task.worktree_path()
                .ok_or_else(|| MaccError::Validation("Missing repair owner".into()))?,
        );
        let head = git(path, &["rev-parse", "HEAD"])?;
        if git(supervisor, &["rev-parse", "HEAD"])? != head {
            return Err(MaccError::Validation(
                "Repair and worker bases differ; reconcile the worker before handoff".into(),
            ));
        }
        let index = git(path, &["write-tree"])?;
        let original = crate::git::worktree_content_tree(path)?;
        let stamp = format!(
            "{} +0000",
            git(path, &["log", "-1", "--format=%ct", &head])?
        );
        let snapshot = backup_commit(
            path,
            &original,
            &head,
            "wip: retained worker before supervisor patch",
            &stamp,
        )?;
        let patch = backup_commit(
            supervisor,
            &git(supervisor, &["write-tree"])?,
            &head,
            "wip: isolated supervisor patch",
            &stamp,
        )?;
        let merged = merge_tree(path, &snapshot, &patch, &snapshot)?;
        if merged == original {
            return Err(MaccError::Validation(
                "Supervisor patch adds nothing to retained work; unchanged retry refused".into(),
            ));
        }
        Ok(Self {
            revision: super::super::control::task_revision(task)?,
            head,
            index,
            original,
            snapshot,
            merged,
        })
    }

    pub fn tree(&self) -> &str {
        &self.merged
    }

    /// Keep a private checkout and index for tests. The staged diff is exactly the
    /// supervisor contribution relative to the unfinished worker snapshot.
    pub fn checkout(&self, root: &Path, dest: &Path) -> Result<()> {
        git(
            root,
            &[
                "clone",
                "-q",
                "--shared",
                "--no-checkout",
                "--",
                ".",
                dest.to_str()
                    .ok_or_else(|| MaccError::Validation("Invalid temporary path".into()))?,
            ],
        )?;
        git(dest, &["checkout", "-q", "--detach", &self.snapshot])?;
        git(
            dest,
            &["read-tree", "-m", "-u", &self.original, &self.merged],
        )?;
        Ok(())
    }

    pub(crate) fn apply(&self, root: &Path, task: &Task, reference: &str) -> Result<String> {
        if self.revision != super::super::control::task_revision(task)? {
            return Err(MaccError::Validation(
                "Stale supervisor handoff; task changed".into(),
            ));
        }
        let _locks = super::super::worktree_roles::retained_locks(root, task)?;
        reconcile_inner(
            root,
            task,
            reference,
            Some(&self.head),
            None,
            Some(self),
            |_| Ok(()),
        )
    }

    pub(super) fn check(&self, target: &str, tree: &str, index: &str) -> Result<()> {
        if target != self.head || index != self.index || tree != self.original {
            return Err(MaccError::Validation("Supervisor handoff deferred: reference, worker content or index changed after verification".into()));
        }
        Ok(())
    }
}
