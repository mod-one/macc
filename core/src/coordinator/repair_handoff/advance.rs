//! A reversible plan for bringing retained changes onto a newer reference.
use super::*;

pub struct Advance {
    pub(super) head: String,
    branch: String,
    index: String,
    content: String,
    pub(super) target: String,
    base: String,
    next_index: String,
    pub(super) merged: String,
    backup: String,
}

impl Advance {
    pub fn backup(&self) -> &str {
        &self.backup
    }

    pub async fn supervisor(
        path: &Path,
        target: &str,
        generated_config: bool,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<Self> {
        let plan = Self::plan(path, target, "supervisor", generated_config, resolver).await?;
        // Materialize the exact proposed tree off-slot before advancing any files.
        let preview = tempfile::tempdir().map_err(crate::persistent::error)?;
        let revision = merge::commit(path, &plan.merged, target, "wip: preview supervisor replay")?;
        merge::clone_at(path, preview.path(), &revision)?;
        if crate::git::worktree_content_tree(preview.path())? != plan.merged {
            return Err(MaccError::Validation(format!("Reconciliation deferred: preview does not reproduce the planned tree. Original at {}",plan.backup)));
        }
        Ok(plan)
    }

    pub(super) async fn plan(
        path: &Path,
        target: &str,
        role: &str,
        generated_config: bool,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<Self> {
        let head = git(path, &["rev-parse", "HEAD"])?;
        let branch = git(path, &["branch", "--show-current"])?;
        if branch.is_empty()
            || [
                "MERGE_HEAD",
                "CHERRY_PICK_HEAD",
                "REVERT_HEAD",
                "rebase-apply",
                "rebase-merge",
            ]
            .iter()
            .any(|name| {
                git(path, &["rev-parse", "--git-path", name])
                    .map_or(true, |p| path.join(p).exists())
            })
        {
            return Err(MaccError::Validation(
                "Reconciliation requires an owned branch without a pending Git operation".into(),
            ));
        }
        let index = git(path, &["write-tree"])?;
        let content = crate::git::worktree_content_tree(path)?;
        let (local, staged, backup) =
            pin_original(path, &head, &content, &index, role == "supervisor")?;
        // A receipted copy of project settings can have been staged by an older
        // validation run. Remove it only from the private merge inputs, after
        // pinning the actual index and worktree. The new base owns that path.
        let (local, staged) = if generated_config {
            let without_copy = |tree: &str| -> Result<String> {
                let scratch = tempfile::tempdir().map_err(crate::persistent::error)?;
                let file = scratch.path().join("index");
                let run = |args: &[&str]| -> Result<String> {
                    let out = crate::git::run_git_output_with_env(
                        path,
                        args,
                        &[("GIT_INDEX_FILE", &file.to_string_lossy())],
                        "normalize supervisor config",
                    )?;
                    if !out.status.success() {
                        return Err(MaccError::Validation(format!(
                            "Cannot isolate generated configuration. Original at {backup}"
                        )));
                    }
                    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
                };
                run(&["read-tree", tree])?;
                run(&[
                    "restore",
                    "--source=HEAD",
                    "--staged",
                    "--",
                    ".macc/macc.yaml",
                ])?;
                merge::commit(
                    path,
                    &run(&["write-tree"])?,
                    &head,
                    "wip: application changes only",
                )
            };
            (without_copy(&content)?, without_copy(&index)?)
        } else {
            (local, staged)
        };
        let target = target.to_owned();
        // Supervisor commits become staged changes for revalidation. Its caller
        // has verified the incident base and owns the original branch.
        let ancestor = git(path, &["merge-base", &head, &target])?;
        let base = if role == "supervisor" || ancestor == head {
            target.clone()
        } else if ancestor == target {
            head.clone()
        } else {
            let tree =
                merge::combine(path, &head, &target, &backup, "worker-history", resolver).await?;
            git(
                path,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &head,
                    "-p",
                    &target,
                    "-m",
                    "wip: preserve worker history during repair",
                ],
            )?
        };
        let merged = if head == target {
            content.clone()
        } else {
            merge::combine(path, &local, &target, &backup, role, resolver).await?
        };
        let next_index = if head == target {
            index.clone()
        } else if index == content {
            merged.clone()
        } else {
            // The index can hold different edits to the same lines. Do not silently
            // substitute a resolution meant for the working copy.
            merge::combine(
                path,
                &staged,
                &target,
                &backup,
                &format!("{role}-index"),
                resolver,
            )
            .await?
        };
        Ok(Self {
            head,
            branch,
            index,
            content,
            target,
            base,
            next_index,
            merged,
            backup,
        })
    }

    pub fn apply_supervisor(&self, path: &Path, reference: &str) -> Result<()> {
        if !self.branch.starts_with("macc/supervisor/") {
            return Err(MaccError::Validation(
                "Supervisor slot ownership changed".into(),
            ));
        }
        self.install(path, reference, &self.merged).map(|_| ())
    }

    pub(super) fn install(&self, path: &Path, reference: &str, result: &str) -> Result<String> {
        let check = || {
            if git(path, &["rev-parse", &format!("refs/heads/{reference}")])? != self.target
                || git(path, &["branch", "--show-current"])? != self.branch
                || git(path, &["rev-parse", "HEAD"])? != self.head
                || git(path, &["write-tree"])? != self.index
            {
                return Err(MaccError::Validation(format!("Reconciliation deferred: reference, branch or index changed. Work preserved at {}",self.backup)));
            }
            Ok(())
        };
        check()?;
        checkout_content(path, &self.content, result, &self.head, &self.backup, check)?;
        if crate::git::worktree_content_tree(path)? != result {
            return Err(MaccError::Validation(format!(
                "Reconciled content changed. Original at {}",
                self.backup
            )));
        }
        check()?;
        if self.base != self.head {
            git(path, &["read-tree", &self.next_index])?;
            if let Err(error) = git(
                path,
                &[
                    "update-ref",
                    &format!("refs/heads/{}", self.branch),
                    &self.base,
                    &self.head,
                ],
            ) {
                if git(path, &["write-tree"])? == self.next_index {
                    git(path, &["read-tree", &self.index])?;
                }
                return Err(MaccError::Validation(format!(
                    "Reconciliation deferred: {error}. Original at {}",
                    self.backup
                )));
            }
        }
        Ok(self.base.clone())
    }
}
