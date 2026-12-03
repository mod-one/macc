use super::{blob, entry, git_id, run, Publication};
use crate::{
    coordinator::{
        decisions::{error, graph::projection_path, Plan},
        integration::publish_commit,
    },
    git, ProjectPaths, Result,
};
use std::path::{Path, PathBuf};

impl Publication {
    fn branch(&self) -> String {
        format!("macc/prd/{}", self.editor)
    }

    fn path(&self, root: &Path) -> Result<PathBuf> {
        let primary = crate::persistent::primary_root(root)?;
        projection_path(
            &primary,
            &format!(".macc/worktree/.prd-editor-{}", self.editor),
        )
    }

    fn owns_editor(&self, root: &Path, path: &Path) -> Result<bool> {
        Ok(git::current_branch_name(path)? == self.branch()
            && git::git_common_dir(path)?
                .canonicalize()
                .map_err(crate::persistent::error)?
                == git::git_common_dir(root)?
                    .canonicalize()
                    .map_err(crate::persistent::error)?)
    }

    pub(super) fn only_prd_changed(
        root: &Path,
        from: &str,
        to: &str,
        source: &str,
        allow_empty: bool,
    ) -> Result<bool> {
        let paths = run(
            root,
            &["diff", "--no-renames", "--name-only", "-z", from, to],
        )?;
        let source = Path::new(source);
        let source = source.strip_prefix(".").unwrap_or(source);
        Ok((allow_empty && paths.is_empty())
            || paths
                .strip_suffix(b"\0")
                .and_then(|path| std::str::from_utf8(path).ok())
                .map(Path::new)
                == Some(source))
    }

    fn validate_commit(&self, root: &Path, sha: &str, plan: &Plan, bytes: &[u8]) -> Result<()> {
        let parents = run(root, &["show", "-s", "--format=%P", sha])?;
        if parents.strip_suffix(b"\n") != Some(self.base.as_bytes())
            || !Self::only_prd_changed(root, &self.base, sha, &plan.source, false)?
            || blob(root, sha, &plan.source)?.as_deref() != Some(bytes)
        {
            return Err(error(
                "PRD editor commit does not contain exactly the approved PRD; work retained",
            ));
        }
        Ok(())
    }

    pub(super) fn commit(&self, root: &Path, plan: &Plan, bytes: &[u8]) -> Result<String> {
        let branch = self.branch();
        let path = self.path(root)?;
        let tip = git::resolve_ref(root, &format!("refs/heads/{branch}"));
        if let Some(sha) = tip.as_deref().filter(|s| *s != self.base) {
            self.validate_commit(root, sha, plan, bytes)?;
            return Ok(sha.to_owned());
        }
        let holders = git::worktrees_for_branch(root, &branch)?;
        if holders.is_empty() {
            if path.exists() {
                return Err(error(format!(
                    "PRD editor path already occupied: {}",
                    path.display()
                )));
            }
            if tip.is_none() {
                git::worktree_add(root, &branch, &path, &self.base)?;
            } else {
                // A crash in worktree add may leave only our reserved branch.
                run(
                    root,
                    &[
                        "worktree",
                        "add",
                        path.to_str()
                            .ok_or_else(|| error("Invalid PRD editor path"))?,
                        &branch,
                    ],
                )?;
            }
        }
        if git::worktrees_for_branch(root, &branch)? != [path.clone()]
            || !self.owns_editor(root, &path)?
        {
            return Err(error("PRD editor assignment changed; work retained"));
        }
        let staged = run(
            &path,
            &[
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--",
                &plan.source,
            ],
        )?;
        if !staged.is_empty()
            && run(&path, &["cat-file", "blob", &format!(":{}", plan.source)])? != bytes
        {
            return Err(error(format!(
                "Staged changes in PRD editor {} retained",
                path.display()
            )));
        }
        let target = projection_path(&path, &plan.source)?;
        let current = match std::fs::read(&target) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(error(e.to_string())),
        };
        if current.as_deref() != Some(bytes) {
            if current != blob(root, &self.base, &plan.source)? {
                return Err(error(format!(
                    "Local edits in PRD editor {} retained",
                    path.display()
                )));
            }
            crate::atomic_write(&ProjectPaths::from_root(&path), &target, bytes)?;
        }
        run(&path, &["--literal-pathspecs", "add", "--", &plan.source])?;
        run(
            &path,
            &[
                "--literal-pathspecs",
                "commit",
                "--only",
                "-m",
                &format!(
                    "Update {} (MACC plan {} v{})",
                    plan.source, plan.id, plan.graph_version
                ),
                "--",
                &plan.source,
            ],
        )?;
        let sha = git::head_commit(&path)?;
        self.validate_commit(root, &sha, plan, bytes)?;
        Ok(sha)
    }

    pub(super) fn publish(&self, root: &Path, plan: &Plan, bytes: &[u8], sha: &str) -> Result<()> {
        self.validate_commit(root, sha, plan, bytes)?;
        let reference = format!("refs/heads/{}", plan.reference_branch);
        let tip = git::resolve_ref(root, &reference).ok_or_else(|| {
            error(format!(
                "Reference {reference} missing. Editor commit {sha} retained"
            ))
        })?;
        if !git::merge_base_is_ancestor(root, sha, &tip)? {
            if !git::merge_base_is_ancestor(root, &self.base, &tip)? {
                return Err(error(format!(
                    "Reference history changed; PRD editor commit {sha} retained"
                )));
            }
            let tip_entry = entry(root, &tip, &plan.source)?;
            if tip_entry != entry(root, &self.base, &plan.source)?
                && tip_entry != entry(root, sha, &plan.source)?
            {
                return Err(error(format!(
                    "PRD changed on {}; editor commit {sha} retained",
                    plan.reference_branch
                )));
            }
            let path = self.path(root)?;
            let integrated = if tip == self.base {
                sha.to_owned()
            } else {
                // Publication can also run inside a task merge receipt check.
                // Compute the merge in the PRD editor without reacquiring the
                // task integration lock or changing either checkout's index.
                if !self.owns_editor(root, &path)? {
                    return Err(error(format!(
                        "PRD editor assignment changed; commit {sha} retained"
                    )));
                }
                let tree = git_id(&path, &["merge-tree", "--write-tree", &tip, sha])?;
                git_id(
                    &path,
                    &[
                        "commit-tree",
                        &tree,
                        "-p",
                        &tip,
                        "-p",
                        sha,
                        "-m",
                        &format!("Merge approved PRD {}", plan.source),
                    ],
                )?
            };
            if !Self::only_prd_changed(root, &tip, &integrated, &plan.source, true)?
                || blob(root, &integrated, &plan.source)?.as_deref() != Some(bytes)
            {
                return Err(error("Integrated PRD differs from the approved contents"));
            }
            if let Some(detail) =
                publish_commit(root, &plan.reference_branch, &integrated, &tip, &[path])?
                    .failure_detail()
            {
                return Err(error(format!("PRD editor commit {sha} retained: {detail}. Retry with macc decisions recover.")));
            }
        }
        if !git::merge_base_is_ancestor(root, sha, &reference)?
            || blob(root, &reference, &plan.source)?.as_deref() != Some(bytes)
        {
            return Err(error(format!(
                "Reference branch no longer contains the approved PRD from {sha}"
            )));
        }
        // Only release our own clean, merged editor. Never force-remove work.
        let path = self.path(root)?;
        let branch = self.branch();
        let branch_ref = format!("refs/heads/{branch}");
        if git::resolve_ref(root, &branch_ref).as_deref() == Some(sha) {
            let holders = git::worktrees_for_branch(root, &branch)?;
            if holders == [path.clone()] && self.owns_editor(root, &path)? {
                if !run(
                    &path,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--ignored",
                        "--untracked-files=all",
                    ],
                )?
                .is_empty()
                {
                    tracing::warn!(editor = %path.display(), commit = sha, "PRD published; retaining editor with local changes");
                    return Ok(());
                }
                git::worktree_remove(root, &path, false)?;
            } else if !holders.is_empty() {
                return Err(error(format!(
                    "PRD published; editor branch moved to a different worktree: {holders:?}"
                )));
            }
            run(root, &["update-ref", "-d", &branch_ref, sha])?;
        }
        Ok(())
    }
}
