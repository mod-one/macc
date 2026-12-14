//! A fix may finish resolving a merge of its own integration branch. Capture
//! the parent with the index, but leave the commit to the phase runner.
use super::{
    error,
    git_state::{git, text},
    slot_reassignment,
};
use crate::Result;
use std::path::Path;

pub(crate) fn resolved_parent(root: &Path, wt: &Path, task: &str) -> Result<Option<String>> {
    let path = text(
        wt,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "MERGE_HEAD",
        ],
    )?;
    let path = Path::new(&path);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(m) if m.is_file() && m.len() <= 66 => (),
        _ => return Err(error("Invalid MERGE_HEAD; retained work preserved")),
    }
    let raw = std::fs::read_to_string(path).map_err(|e| error(e.to_string()))?;
    let parent = raw.trim_end();
    let metadata = crate::read_worktree_metadata(wt)?
        .ok_or_else(|| error("Merge requires a managed worker"))?;
    if !matches!(parent.len(), 40 | 64)
        || !parent.bytes().all(|b| b.is_ascii_hexdigit())
        || !slot_reassignment::slot(root, wt, task)
        || metadata.branch == metadata.base
        || metadata.base != crate::git::current_branch_name(root)?
        || text(wt, &["rev-parse", "ORIG_HEAD"])? != text(wt, &["rev-parse", "HEAD"])?
        || !crate::git::merge_base_is_ancestor(wt, parent, &text(root, &["rev-parse", "HEAD"])?)?
        || !git(wt, &["ls-files", "-u", "-z"])?.is_empty()
        || !git(wt, &["diff", "--name-only", "-z"])?.is_empty()
    {
        return Err(error("MERGE_HEAD requires reconciliation: verify worker, integration parent, conflicts and unstaged files; work preserved"));
    }
    git(wt, &["diff", "--cached", "--check"])?;
    Ok(Some(parent.into()))
}

/// Only for an interrupted checkpoint. This local commit cannot serve as
/// delivery evidence. The retained fix still runs through all acceptance gates.
pub(crate) fn retain(
    root: &Path,
    registry: &crate::coordinator::model::TaskRegistry,
    task: &crate::coordinator::model::Task,
) -> Result<()> {
    use crate::coordinator::{scoped_prd, worktree_roles};
    let wt = Path::new(
        task.worktree_path()
            .ok_or_else(|| error("Missing retained worker"))?,
    );
    let _roles = worktree_roles::retained_locks(root, task)?;
    let _idle = super::recovery::idle_worktrees(root, &[wt])?;
    if task.branch() != Some(crate::git::current_branch_name(wt)?.as_str())
        || scoped_prd::worker_busy(registry, wt)
        || registry.tasks.iter().any(|other| {
            other.id != task.id
                && !other.satisfies_dependants()
                && other
                    .worktree_path()
                    .is_some_and(|p| worktree_roles::same_path(Path::new(p), wt))
        })
    {
        return Err(error(
            "Worker changed owner or still active; retained merge preserved",
        ));
    }
    if let Some(parent) = resolved_parent(root, wt, &task.id)? {
        super::git_state::snapshot_inner(wt, None, Some(&parent))?;
        git(
            wt,
            &[
                "commit",
                "-m",
                "wip: retain resolved worker integration for checkpoint validation",
            ],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_resolved_worker_merge_can_be_captured_even_when_base_advances() {
        let temp = super::super::tests::fixture();
        let root = temp.path();
        let wt = root.join(".macc/worktree/worker-01");
        git(
            root,
            &["worktree", "add", "-b", "feature", wt.to_str().unwrap()],
        )
        .unwrap();
        std::fs::create_dir_all(wt.join(".macc")).unwrap();
        std::fs::write(wt.join(".macc/worktree.json"),r#"{"id":"worker-01","slug":"worker-01","tool":"test","branch":"feature","base":"main"}"#).unwrap();
        std::fs::copy(root.join("worktree.prd.json"), wt.join("worktree.prd.json")).unwrap();
        for (dir, value) in [(&*wt, "worker"), (root, "base")] {
            std::fs::write(dir.join("code.txt"), value).unwrap();
            git(dir, &["commit", "-am", value]).unwrap();
        }
        let parent = text(root, &["rev-parse", "HEAD"]).unwrap();
        assert!(git(&wt, &["merge", "--no-commit", "--no-ff", "main"]).is_err());
        assert!(resolved_parent(root, &wt, "A").is_err());
        std::fs::write(wt.join("code.txt"), "resolved\n").unwrap();
        git(&wt, &["add", "code.txt"]).unwrap();
        assert!(resolved_parent(root, &wt, "foreign").is_err());
        git(root, &["commit", "--allow-empty", "-m", "advance"]).unwrap();
        assert_eq!(
            resolved_parent(root, &wt, "A").unwrap(),
            Some(parent.clone())
        );
        assert!(super::super::git_state::snapshot(&wt).is_err());
        super::super::git_state::snapshot_inner(&wt, None, Some(&parent)).unwrap();
        let registry=crate::coordinator::model::TaskRegistry::from_value(&serde_json::json!({"tasks":[{"id":"A","state":"blocked","worktree":{"branch":"feature","worktree_path":wt}}]})).unwrap();
        retain(root, &registry, &registry.tasks[0]).unwrap();
        assert_eq!(text(&wt, &["rev-parse", "HEAD^2"]).unwrap(), parent);
        assert_eq!(text(&wt, &["show", "HEAD:code.txt"]).unwrap(), "resolved");
        assert_eq!(resolved_parent(root, &wt, "A").unwrap(), None);
    }
}
