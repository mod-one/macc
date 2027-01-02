//! A supervisor patch for a retained worker is unfinished work, never a publication.
use super::*;

pub struct Overlay {
    revision: String,
    advance: Advance,
    snapshot: String,
    merged: String,
}

impl Overlay {
    /// Start a correction from the worker's complete tree, including unstaged
    /// and untracked files. The original index stays pinned separately.
    pub async fn isolate(root: &Path, task: &Task, target: &str, dest: &Path) -> Result<Self> {
        task.require_released()?;
        let (worker, _, _lock) = owned_worker(root, task)?;
        let advance = Advance::plan(worker, target, "worker", false, None).await?;
        let snapshot = merge::commit(
            worker,
            &advance.merged,
            target,
            "wip: retained correction input",
        )?;
        merge::clone_at(root, dest, &snapshot)?;
        Ok(Self {
            revision: super::super::control::task_revision(task)?,
            merged: advance.merged.clone(),
            advance,
            snapshot,
        })
    }

    /// Import only the staged delta through a private index. Do not fetch
    /// branches from an agent-controlled clone or write the worker's index.
    pub fn capture_correction(&mut self, root: &Path, dest: &Path) -> Result<()> {
        let expected = git(dest, &["write-tree"])?;
        if git(dest, &["rev-parse", "HEAD"])? != self.snapshot || expected == self.advance.merged {
            return Err(MaccError::Validation(
                "Correction changed HEAD or left the worker unchanged".into(),
            ));
        }
        let diff = tempfile::NamedTempFile::new().map_err(crate::persistent::error)?;
        let file = diff
            .path()
            .to_str()
            .ok_or_else(|| MaccError::Validation("Invalid temporary path".into()))?;
        git(
            dest,
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--binary",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                &format!("--output={file}"),
                &self.snapshot,
            ],
        )?;
        let index = checkout::PrivateIndex::new(root)?;
        index.run(root, &["read-tree", &self.advance.merged])?;
        index.run(root, &["apply", "--cached", "--whitespace=nowarn", file])?;
        if index.run(root, &["write-tree"])? != expected {
            return Err(MaccError::Validation(
                "Imported correction differs from staged worker candidate".into(),
            ));
        }
        self.merged = expected;
        Ok(())
    }

    /// Reconcile both sides against the same reference before computing the
    /// supervisor delta. No live branch or index changes during validation.
    pub async fn preview(
        task: &Task,
        supervisor: &Path,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<Self> {
        Self::preview_excluding(task, supervisor, resolver, &[]).await
    }

    /// Omit separately added out-of-scope files in a private index, leaving the
    /// supervisor's original index and working copy intact.
    pub async fn preview_excluding(
        task: &Task,
        supervisor: &Path,
        resolver: Option<&dyn ConflictResolver>,
        excluded: &[String],
    ) -> Result<Self> {
        let path = Path::new(
            task.worktree_path()
                .ok_or_else(|| MaccError::Validation("Missing repair owner".into()))?,
        );
        let target = git(supervisor, &["rev-parse", "HEAD"])?;
        let advance = Advance::plan(path, &target, "worker", false, resolver).await?;
        let snapshot = merge::commit(
            path,
            &advance.merged,
            &target,
            "wip: retained worker before supervisor patch",
        )?;
        let mut tree = git(supervisor, &["write-tree"])?;
        if !excluded.is_empty() {
            let index = checkout::PrivateIndex::new(supervisor)?;
            index.run(supervisor, &["read-tree", &tree])?;
            for name in excluded {
                if !git(
                    supervisor,
                    &["--literal-pathspecs", "ls-tree", &target, "--", name],
                )?
                .is_empty()
                    || !git(
                        supervisor,
                        &["--literal-pathspecs", "ls-tree", &snapshot, "--", name],
                    )?
                    .is_empty()
                {
                    return Err(MaccError::Validation(format!(
                        "Cannot omit existing file {name}"
                    )));
                }
                index.run(supervisor, &["update-index", "--force-remove", "--", name])?;
            }
            tree = index.run(supervisor, &["write-tree"])?;
        }
        let patch = merge::commit(supervisor, &tree, &target, "wip: isolated supervisor patch")?;
        let merged = match resolver {
            Some(resolver) => {
                journal::Journal::open(
                    path,
                    task,
                    supervisor,
                    &advance,
                    &patch,
                    resolver.authority(),
                )?
                .reconcile(path, &snapshot, advance.backup(), resolver)
                .await?
            }
            None => {
                merge::combine(path, &snapshot, &patch, advance.backup(), "handoff", None).await?
            }
        };
        if merged == advance.merged {
            return Err(MaccError::Validation(
                "Supervisor patch adds nothing to retained work; unchanged retry refused".into(),
            ));
        }
        Ok(Self {
            revision: super::super::control::task_revision(task)?,
            advance,
            snapshot,
            merged,
        })
    }

    pub fn backup(&self) -> &str {
        self.advance.backup()
    }
    pub fn tree(&self) -> &str {
        &self.merged
    }

    pub fn checkout(&self, root: &Path, dest: &Path) -> Result<()> {
        merge::clone_at(root, dest, &self.snapshot)?;
        git(
            dest,
            &["read-tree", "-m", "-u", &self.advance.merged, &self.merged],
        )?;
        Ok(())
    }

    pub(crate) fn apply(&self, root: &Path, task: &Task, reference: &str) -> Result<String> {
        if self.merged == self.advance.merged
            || self.revision != super::super::control::task_revision(task)?
        {
            return Err(MaccError::Validation(
                "Stale supervisor handoff; task changed".into(),
            ));
        }
        let _locks = super::super::worktree_roles::retained_locks(root, task)?;
        reconcile_inner(
            root,
            task,
            reference,
            Some(&self.advance.head),
            None,
            Some(Preview::Overlay(self)),
            |_| Ok(()),
        )
    }

    pub(super) fn install(&self, path: &Path, reference: &str) -> Result<String> {
        self.advance.install(path, reference, &self.merged)
    }
}
