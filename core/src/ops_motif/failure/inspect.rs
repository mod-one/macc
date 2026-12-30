//! Read-only failure inspection. The inventory is independent of the patch preview limits.
use crate::coordinator::{model::TaskRegistry, worktree_roles as roles};
use crate::{git, session_store::checkpoints::review, MaccError, ProjectPaths, Result};
use std::path::PathBuf;

const NAME_LIMIT: usize = 40;
const PATH_BYTES: usize = 240;

fn assigned_worker(paths: &ProjectPaths, registry: &TaskRegistry, id: &str) -> Result<PathBuf> {
    let root = &paths.root;
    let task = registry
        .find_task(id)
        .ok_or_else(|| MaccError::Validation(format!("Unknown task {id:?}")))?;
    let (Some(worker), Some(branch)) = (task.worktree_path(), task.branch()) else {
        return Err(roles::conflict(format!(
            "Task {id:?} has no assigned worker and branch"
        )));
    };
    let worker = root.join(worker);
    if id.trim().is_empty()
        || roles::same_path(&worker, root)
        || !roles::performer(root, &worker)
        || git::current_branch_name(&worker)? != branch
        || !git::worktrees_for_branch(root, branch)?
            .iter()
            .any(|path| roles::same_path(path, &worker))
        || registry.tasks.iter().any(|other| {
            !std::ptr::eq(task, other)
                && (other.id == id
                    || other
                        .worktree_path()
                        .is_some_and(|p| roles::same_path(&root.join(p), &worker)))
        })
    {
        return Err(roles::conflict(format!(
            "Cannot verify an exclusive worker for task {id:?} on branch {branch:?}"
        )));
    }
    Ok(worker)
}

#[derive(Default)]
struct Names {
    count: usize,
    preview: String,
}

impl Names {
    fn record(&mut self, path: &[u8]) {
        self.count += 1;
        if self.count > NAME_LIMIT {
            return;
        }
        // Git paths can contain control bytes and need not be UTF-8.
        let prefix = &path[..path.len().min(PATH_BYTES)];
        let escaped = crate::save::redact_secrets_in_text(&prefix.escape_ascii().to_string());
        self.preview.push_str(&format!("  \"{escaped}\""));
        if prefix.len() != path.len() {
            self.preview.push_str(" [name truncated]");
        }
        self.preview.push('\n');
    }

    fn render(&self, out: &mut String, title: &str) {
        out.push_str(&format!("{title}: {}\n", self.count));
        out.push_str(&self.preview);
        if self.count > NAME_LIMIT {
            out.push_str(&format!(
                "  [{} more names omitted]\n",
                self.count - NAME_LIMIT
            ));
        }
    }
}

pub fn inspect_diff(paths: &ProjectPaths, registry: &TaskRegistry, id: &str) -> Result<String> {
    let worker = assigned_worker(paths, registry, id)?;
    let index = git::EvidenceIndex::copy(&worker)?;
    // One XY record per path, even when both the index and working copy changed.
    // Disable rename folding so neither endpoint can disappear from the inventory.
    let status = git::worktree_command(&worker)
        .env("GIT_INDEX_FILE", index.path())
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .output()
        .map_err(|source| MaccError::Io {
            action: "inspect worker changes".into(),
            path: worker.display().to_string(),
            source,
        })?;
    if !status.status.success() {
        return Err(MaccError::Git {
            operation: "inspect worker changes".into(),
            message: String::from_utf8_lossy(&status.stderr)
                .trim()
                .escape_debug()
                .to_string(),
        });
    }
    let mut tracked = Names::default();
    let mut untracked = Names::default();
    for record in status.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        match record {
            [b'?', b'?', b' ', path @ ..] if !path.is_empty() => untracked.record(path),
            [_, _, b' ', path @ ..] if !path.is_empty() => tracked.record(path),
            _ => {
                return Err(MaccError::Git {
                    operation: "inspect worker changes".into(),
                    message: "Invalid Git status record".into(),
                })
            }
        }
    }
    let mut out = format!("Task {id:?} in worker {worker:?}\n");
    tracked.render(&mut out, "Tracked changes");
    untracked.render(&mut out, "Untracked files");
    if tracked.count == 0 && untracked.count == 0 {
        out.push_str("No local changes found in worktree. Ignored files excluded.\n");
    } else {
        out.push_str("Ignored files excluded. Untracked and binary contents omitted.\n");
        if tracked.count != 0 {
            out.push_str(
                "Tracked text patches are bounded. Known credential patterns are redacted.\n",
            );
            review::tracked_patches(&mut out, &worker, index.path(), None, &["--"])?;
        }
    }
    Ok(out)
}
