//! Git evidence capture without writes to the worker's index.
use super::{run_git_output_with_env, MaccError, Path, PathBuf, Result};

/// Tree id of a worktree's full content (tracked, staged and untracked,
/// honouring ignore rules), computed through a scratch index so the worktree's
/// own index is left exactly as it was.
pub fn worktree_content_tree(worktree: &Path) -> Result<String> {
    snapshot_tree(worktree, true)
}

/// Even with optional locks disabled, write-tree can update the index cache.
/// Compute the staged tree on a private copy without adding working files.
pub(crate) fn worktree_index_tree(worktree: &Path) -> Result<String> {
    snapshot_tree(worktree, false)
}

/// Git 2.43 can refresh a cold index during diff even with optional locks
/// disabled. Keep Git's accurate stat refresh, but confine it to this copy.
pub(crate) struct EvidenceIndex(PathBuf);

impl Drop for EvidenceIndex {
    fn drop(&mut self) {
        // Never remove a lock, even on a scratch index.
        let _ = std::fs::remove_file(&self.0);
    }
}

impl EvidenceIndex {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn copy(worktree: &Path) -> Result<Self> {
        let located = super::worktree_command(worktree)
            .args([
                "--no-optional-locks",
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index",
            ])
            .output()
            .map_err(|source| MaccError::Io {
                path: worktree.display().to_string(),
                action: "locate worktree index".into(),
                source,
            })?;
        if !located.status.success() {
            return Err(MaccError::Git {
                operation: "locate worktree index".into(),
                message: String::from_utf8_lossy(&located.stderr).trim().to_string(),
            });
        }
        let index = PathBuf::from(String::from_utf8_lossy(&located.stdout).trim());
        if !index.is_absolute() {
            return Err(MaccError::Git {
                operation: "locate worktree index".into(),
                message: "Expected absolute index path".into(),
            });
        }
        // Dispatch, acknowledgement and supervisor evidence can inspect the same worker concurrently.
        let scratch = index.with_extension(format!("content-snapshot-{}", uuid::Uuid::new_v4()));
        let io = |source: std::io::Error| MaccError::Io {
            path: scratch.display().to_string(),
            action: "prepare scratch index".into(),
            source,
        };
        if index.try_exists().map_err(io)? {
            // Seeding from the real index keeps its stat cache: unchanged files are not re-hashed.
            // Preserve the Git racy-clean boundary. A fresh copy timestamp can
            // hide a same-size edit made in the index timestamp's clock tick.
            let mut source = std::fs::File::open(&index).map_err(io)?;
            let modified = source.metadata().and_then(|m| m.modified()).map_err(io)?;
            let mut target = std::fs::File::create_new(&scratch).map_err(io)?;
            if let Err(e) =
                std::io::copy(&mut source, &mut target).and_then(|_| target.set_modified(modified))
            {
                let _ = std::fs::remove_file(&scratch);
                return Err(io(e));
            }
        }
        Ok(Self(scratch))
    }
}

fn snapshot_tree(worktree: &Path, include_worktree: bool) -> Result<String> {
    let scratch = EvidenceIndex::copy(worktree)?;
    let scratch_text = scratch.path().to_string_lossy().into_owned();
    let envs = [
        ("GIT_INDEX_FILE", scratch_text.as_str()),
        ("GIT_OPTIONAL_LOCKS", "0"),
    ];
    let run = |args: &[&str]| -> Result<String> {
        let output = run_git_output_with_env(worktree, args, &envs, "snapshot worktree content")?;
        if !output.status.success() {
            return Err(MaccError::Git {
                operation: "worktree_content_tree".into(),
                message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    if include_worktree {
        run(&["add", "--all"])?;
    }
    run(&["write-tree"])
}
