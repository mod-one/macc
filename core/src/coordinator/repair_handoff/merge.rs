//! Compute merges using Git objects only. Only a scoped text conflict may
//! reach the resolver. Its checkout has a private index, refs and object store.
use super::*;
use std::path::Component;

#[async_trait::async_trait]
pub trait ConflictResolver: Sync {
    /// Contract and decision authority used to scope resumable previews.
    fn authority(&self) -> &str {
        ""
    }

    fn stage_authority(&self) -> Result<String> {
        Ok(self.authority().to_owned())
    }

    fn technical_attempts(&self) -> usize {
        1
    }

    async fn resolve_remaining(
        &self,
        checkout: &Path,
        stage: &str,
        conflicts: &[String],
        _attempt: usize,
    ) -> Result<()> {
        self.resolve(checkout, stage, conflicts).await
    }

    fn require_combined_resolution(&self) -> bool {
        false
    }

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
    combine_inner(path, left, right, backup, stage, resolver, None).await
}

pub(super) async fn combine_inner(
    path: &Path,
    left: &str,
    right: &str,
    backup: &str,
    stage: &str,
    resolver: Option<&dyn ConflictResolver>,
    journal: Option<&journal::Journal>,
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
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(checkout::failure(
            &output,
            &format!("Cannot preview {stage} merge at {backup}"),
        ));
    }
    let data = String::from_utf8(output.stdout)
        .map_err(|_| MaccError::Validation("Non-UTF8 merge path".into()))?;
    let mut fields = data.split('\0');
    let tree = fields.next().unwrap_or_default();
    if tree.is_empty() {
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
    // Load the contract lazily so clean fast-forwards never need a provider.
    // Replay the Git conflict to verify the paths before trusting a saved tree.
    let stage_journal = if journal.is_none() {
        let authority = resolver.stage_authority()?;
        if authority.is_empty() {
            None
        } else {
            let j = journal::Journal::stage(path, left, right, backup, stage, &authority)?;
            if let Some(done) = j.completed(path)? {
                resolution::check_delta(path, tree, &done, &paths)?;
                if !resolution::remaining(path, &done, &paths)?.is_empty() {
                    return Err(fail());
                }
                return Ok(done);
            }
            Some(j)
        }
    } else {
        None
    };
    let journal = journal.or(stage_journal.as_ref());
    let mut previous = journal.map(|j| j.partial(path)).transpose()?.flatten();
    let mut input = tree.to_owned();
    if let Some(prior) = &previous {
        resolution::check_delta(path, tree, prior, &paths)?;
        input = git(path, &["rev-parse", &format!("{prior}^{{tree}}")])?;
    }
    let attempts = if journal.is_some() {
        resolver.technical_attempts().clamp(1, 10)
    } else {
        1
    };
    for attempt in 1..=attempts {
        let pending = resolution::remaining(path, &input, &paths)?;
        if pending.is_empty() || (input == tree && pending.len() != paths.len()) {
            return Err(fail());
        }
        let current: Vec<_> = pending.iter().map(|(p, _)| p.clone()).collect();
        let dir = tempfile::tempdir().map_err(crate::persistent::error)?;
        let temp = dir.path();
        let staged = commit(path, &input, left, "wip: isolated conflict preview")?;
        clone_at(path, temp, &staged)?;
        let mut modes = Vec::new();
        for name in &paths {
            if !Path::new(name)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
                || name.split('/').any(|p| {
                    matches!(
                        p,
                        ".git" | ".macc" | ".github" | "prd" | "prd.json" | ".gitattributes"
                    ) || crate::coordinator::decisions::agent_control_component(p)
                        || p.starts_with(".env")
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
            if current.contains(name) && (!text.contains("<<<<<<< ") || !text.contains(">>>>>>> "))
            {
                return Err(fail());
            }
            modes.push(mode.to_string());
        }
        let resolution_result = resolver
            .resolve_remaining(temp, stage, &current, attempt)
            .await;
        if git(temp, &["rev-parse", "HEAD"])? != staged {
            return Err(fail());
        }
        let observed = crate::git::worktree_content_tree(temp)?;
        resolution::check_delta(temp, &input, &observed, &current)?;
        // Import only the reviewed paths, never the temporary checkout's Git metadata.
        let index = checkout::PrivateIndex::new(path)?;
        let run = |args: &[&str]| index.run(path, args);
        run(&["read-tree", &input])?;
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
            if text.trim().is_empty() || text.contains('\0') {
                return Err(fail());
            }
            if journal.is_some() && current.contains(name) {
                let before = resolution::blob(path, &input, name)?;
                if !resolution::preserves_resolutions(&before, &text) {
                    return Err(MaccError::Validation(format!("MACC-REPAIR-CONFLICT: resolver changed text outside the unresolved blocks of {name}. Original work preserved.")));
                }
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
            if resolver.require_combined_resolution() {
                for side in [left, right] {
                    if git(path, &["rev-parse", "--verify", &format!("{side}:{name}")])? == blob {
                        return Err(fail());
                    }
                }
            }
            run(&["update-index", "--cacheinfo", &mode, &blob, name])?;
        }
        let resolved = run(&["write-tree"])?;
        if resolved != observed {
            return Err(fail());
        }
        let rest = resolution::remaining(path, &resolved, &paths)?;
        if rest.is_empty() {
            resolution_result?;
            if let Some(j) = &stage_journal {
                j.record(path, &resolved, false, None)?;
            }
            return Ok(resolved);
        }
        if let Some(j) = journal {
            // Never replace a good partial with malformed markers, edits to
            // conflict alternatives, or a retry that simply moved markers.
            if resolved != input && resolution::progress(path, &input, &resolved, &current)? {
                previous = Some(j.record(path, &resolved, true, previous.as_deref())?);
                input = resolved;
            }
            resolution_result?;
            if attempt < attempts {
                continue;
            }
        } else {
            resolution_result?;
            input = resolved;
        }
        let saved = previous
            .as_ref()
            .and_then(|_| journal.map(|j| j.partial_ref()));
        let remaining = resolution::remaining(path, &input, &paths)?;
        return Err(resolution::refusal(
            stage,
            &remaining,
            backup,
            saved.as_deref(),
        ));
    }
    Err(fail())
}

pub(super) fn commit(path: &Path, tree: &str, parent: &str, message: &str) -> Result<String> {
    let stamp = format!(
        "{} +0000",
        git(path, &["log", "-1", "--format=%ct", parent])?
    );
    backup_commit(path, tree, parent, message, &stamp)
}
