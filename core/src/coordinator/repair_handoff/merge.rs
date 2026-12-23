//! Compute merges using Git objects only. Only a scoped text conflict may
//! reach the resolver. Its checkout has a private index, refs and object store.
use super::*;
use std::path::Component;

#[async_trait::async_trait]
pub trait ConflictResolver: Sync {
    async fn resolve(&self, checkout: &Path, stage: &str, conflicts: &[String]) -> Result<()>;
}

pub(super) fn clone_at(root: &Path, dest: &Path, commit: &str) -> Result<()> {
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
    git(dest, &["remote", "remove", "origin"])?;
    git(dest, &["checkout", "-q", "--detach", commit])?;
    Ok(())
}

pub(super) async fn combine(
    path: &Path,
    left: &str,
    right: &str,
    backup: &str,
    stage: &str,
    resolver: Option<&dyn ConflictResolver>,
) -> Result<String> {
    let output = crate::git::run_git_output_mapped(
        path,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            left,
            right,
        ],
        "preview retained changes",
    )?;
    let data = String::from_utf8(output.stdout)
        .map_err(|_| MaccError::Validation("Non-UTF8 merge path".into()))?;
    let mut fields = data.split('\0');
    let tree = fields.next().unwrap_or_default();
    if !matches!(output.status.code(), Some(0 | 1)) || tree.is_empty() {
        return Err(MaccError::Validation(format!(
            "Cannot preview {stage} merge at {backup}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    if output.status.success() {
        return Ok(tree.to_owned());
    }
    let paths: Vec<_> = fields
        .take_while(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let fail = || {
        MaccError::Validation(format!(
            "MACC-REPAIR-CONFLICT: {stage} has unresolved paths {}. Work preserved at {backup}",
            paths.join(", ")
        ))
    };
    let resolver = resolver.ok_or_else(fail)?;
    if paths.is_empty() {
        return Err(fail());
    }
    let dir = tempfile::tempdir().map_err(crate::persistent::error)?;
    let temp = dir.path();
    let staged = commit(path, tree, left, "wip: isolated conflict preview")?;
    clone_at(path, temp, &staged)?;
    let mut modes = Vec::new();
    for name in &paths {
        if !Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
            || name.split('/').any(|p| {
                matches!(
                    p,
                    ".git"
                        | ".macc"
                        | ".github"
                        | ".claude"
                        | ".codex"
                        | "prd"
                        | "prd.json"
                        | "AGENTS.md"
                        | ".gitattributes"
                ) || p.starts_with(".env")
                    || p.ends_with(".prd.json")
                    || p.starts_with("prd_")
            })
        {
            return Err(fail());
        }
        let entry = git(path, &["--literal-pathspecs", "ls-tree", tree, "--", name])?;
        let mode = entry.split_whitespace().next().unwrap_or("");
        if !matches!(mode, "100644" | "100755") {
            return Err(fail());
        }
        let text = std::fs::read_to_string(temp.join(name)).map_err(|_| fail())?;
        if !text.contains("<<<<<<< ") || !text.contains(">>>>>>> ") {
            return Err(fail());
        }
        modes.push(mode.to_string());
    }
    resolver.resolve(temp, stage, &paths).await?;
    if git(temp, &["rev-parse", "HEAD"])? != staged {
        return Err(fail());
    }
    let observed = crate::git::worktree_content_tree(temp)?;
    let changed = git(
        temp,
        &["diff", "--name-only", "--no-renames", "-z", tree, &observed],
    )?;
    if changed
        .split_terminator('\0')
        .any(|n| !paths.iter().any(|p| p == n))
    {
        return Err(fail());
    }
    // Import only the reviewed paths, never the temporary checkout's Git metadata.
    let scratch = tempfile::tempdir().map_err(crate::persistent::error)?;
    let index = scratch.path().join("resolution-index");
    let run = |args: &[&str]| -> Result<String> {
        let out = crate::git::run_git_output_with_env(
            path,
            args,
            &[("GIT_INDEX_FILE", &index.to_string_lossy())],
            "import resolution",
        )?;
        if !out.status.success() {
            return Err(fail());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    run(&["read-tree", tree])?;
    for (name, mode) in paths.iter().zip(modes) {
        let file = temp.join(name);
        if file.is_symlink()
            || !file.is_file()
            || !file
                .canonicalize()
                .map_err(|_| fail())?
                .starts_with(temp.canonicalize().map_err(|_| fail())?)
        {
            return Err(fail());
        }
        let text = std::fs::read_to_string(&file).map_err(|_| fail())?;
        if text.trim().is_empty()
            || text.contains('\0')
            || text
                .lines()
                .any(|s| s.starts_with("<<<<<<<") || s.starts_with(">>>>>>>") || s == "=======")
        {
            return Err(fail());
        }
        let blob = git(
            path,
            &[
                "hash-object",
                "-w",
                "--no-filters",
                "--",
                file.to_str().ok_or_else(fail)?,
            ],
        )?;
        run(&["update-index", "--cacheinfo", &mode, &blob, name])?;
    }
    let resolved = run(&["write-tree"])?;
    if resolved != observed {
        return Err(fail());
    }
    Ok(resolved)
}

pub(super) fn commit(path: &Path, tree: &str, parent: &str, message: &str) -> Result<String> {
    let stamp = format!(
        "{} +0000",
        git(path, &["log", "-1", "--format=%ct", parent])?
    );
    backup_commit(path, tree, parent, message, &stamp)
}
