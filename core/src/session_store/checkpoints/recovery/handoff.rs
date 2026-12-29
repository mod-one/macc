//! A retained decision may advance Git between checkpoint validation and dispatch.
//! Bind the expected merge to the verified pre-checkout checkpoint. An arbitrary
//! descendant, a changed index or unrelated worker edits cannot use this receipt.
use super::*;
use crate::coordinator::{
    model::Task,
    repair_handoff::{checkout, git},
};
use serde::{Deserialize, Serialize};

pub(crate) const VERIFIED: &str = "verified_git_handoff";
mod publication;
pub(crate) use publication::{finalize, transfer_claim};
pub(super) use publication::{verify_published, Proof};
const EVENT: &str = "checkpoint_git_handoff";

#[derive(Serialize, Deserialize)]
struct Receipt {
    // Older handoffs were keyed by checkpoint ID in session_events only.
    #[serde(default)]
    binding: Option<Binding>,
    claim: Option<String>,
    from: String,
    to: String,
    #[serde(default)]
    original_tree: Option<String>,
    original_index: String,
    index: String,
    tree: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Binding {
    checkpoint: String,
    task: String,
    branch: String,
    worktree: String,
    fingerprint: String,
    decision_context_sha256: String,
    contract_receipt_sha256: Option<String>,
}

impl Binding {
    fn new(checkpoint: &Checkpoint) -> Self {
        Self {
            checkpoint: checkpoint.id.clone(),
            task: checkpoint.task_id.clone(),
            branch: checkpoint.branch.clone(),
            worktree: checkpoint.worktree.clone(),
            fingerprint: fingerprint(checkpoint),
            decision_context_sha256: digest(
                json!(checkpoint.decision_context).to_string().as_bytes(),
            ),
            contract_receipt_sha256: checkpoint.validation["contract_receipt_sha256"]
                .as_str()
                .map(str::to_owned),
        }
    }
}

/// Keep dispatch and competing checkpoint publications out of the checkout.
/// No project-wide authority lock is held during the Git operations.
pub(crate) struct CheckoutGuard {
    _capture: reservation::Capture,
}

/// Reserve a stopped worker without issuing a new checkpoint or changing its authority.
pub(crate) fn reserve_restore(root: &Path, task: &str, path: &Path) -> Result<CheckoutGuard> {
    let _guard = lock(root)?;
    let mut capture = reservation::Capture::start(root, task)?;
    if crate::session_store::is_sqlite(root)? {
        let (db, _) = db::readonly(root)?;
        crate::session_store::leases::capture_idle(&db, &path.to_string_lossy(), Some(task))?;
    }
    capture.reserve_owned(root, path)?;
    Ok(CheckoutGuard { _capture: capture })
}

pub(crate) fn prepare(
    root: &Path,
    task: &Task,
    to: &str,
    original_tree: &str,
    original_index: &str,
    index: &str,
    tree: &str,
) -> Result<Option<CheckoutGuard>> {
    if !has_task_checkpoint(root, &task.id)? {
        return Ok(None);
    }
    let (checkpoint, capture) = {
        let _guard = lock(root)?;
        let (db, a) = db::active(root)?;
        let ids = active::ids(root, &db, &a.project_id, &task.id, true)?;
        let Some(id) = ids.first() else {
            return Ok(None);
        };
        let checkpoint = load(&db, id)?;
        let mut capture = reservation::Capture::start(root, &task.id)?;
        capture.reserve(root, &db, Path::new(&checkpoint.worktree))?;
        (checkpoint, capture)
    };
    let path = Path::new(&checkpoint.worktree);
    if task.worktree_path() != Some(checkpoint.worktree.as_str())
        || task.branch() != Some(checkpoint.branch.as_str())
    {
        return Err(error(
            "Retained checkpoint assignment changed before Git handoff",
        ));
    }
    let prior = git_state::snapshot(path)?;
    if prior.revision != checkpoint.source_revision
        || prior.digest != checkpoint.worktree_dirty_digest
        || prior.content_digest != checkpoint.worktree_content_digest
        || prior.branch != checkpoint.branch
        || git(path, &["write-tree"])? != original_index
        || git_state::task_sources(path, &task.id)?.1 != checkpoint.source_hashes
        || crate::coordinator::decisions::checkpoint_binding(root, &task.id)?
            != checkpoint.decision_context
        || !crate::git::run_git_output_mapped(
            path,
            &["merge-base", "--is-ancestor", &prior.revision, to],
            "verify checkpoint ancestry",
        )?
        .status
        .success()
    {
        return Err(error("Retained checkpoint changed before Git handoff"));
    }
    let binding = Binding::new(&checkpoint);
    let receipt = Receipt {
        binding: Some(binding),
        claim: task.task_runtime.claim_id.clone(),
        from: prior.revision,
        to: to.into(),
        original_tree: Some(original_tree.into()),
        original_index: original_index.into(),
        index: index.into(),
        tree: tree.into(),
    };
    let _guard = lock(root)?;
    let (db, fresh) = inspection::idle_checkpoint(root, &checkpoint.id)?;
    let registry = maintenance::registry(root)?;
    if !registry.find_task(&task.id).is_some_and(|owner| {
        owner.task_runtime.claim_id == receipt.claim
            && owner.worktree_path() == task.worktree_path()
            && owner.branch() == task.branch()
    }) || receipt.binding.as_ref() != Some(&Binding::new(&fresh))
    {
        return Err(error(format!(
            "{CODE}: checkpoint or worker ownership changed before Git handoff"
        )));
    }
    db::event(&db, &checkpoint.id, EVENT, json!(receipt))?;
    drop(_guard);
    report(root, &task.id, Step::CheckoutAuthorized);
    Ok(Some(CheckoutGuard { _capture: capture }))
}

pub(super) enum Progress {
    Unchanged,
    Integrated(Proof),
    Pending,
}

pub(super) fn recorded(root: &Path, id: &str) -> Result<Option<String>> {
    let (db, _) = db::active(root)?;
    sql(db.query_row(
        "SELECT payload_json FROM session_events WHERE logical_session_id=?1 AND event_type=?2 ORDER BY rowid DESC LIMIT 1",
        params![id, EVENT], |r| r.get(0)
    ).optional())
}

pub(super) fn verify(
    root: &Path,
    id: &str,
    before: &Value,
    after: &Value,
    apply: bool,
) -> Result<Progress> {
    let Some(raw) = recorded(root, id)? else {
        if before["reason"] == VERIFIED {
            let checkpoint: Checkpoint =
                serde_json::from_value(before.clone()).map_err(|e| error(e.to_string()))?;
            let registry = maintenance::registry(root)?;
            let task = registry
                .find_task(&checkpoint.task_id)
                .ok_or_else(|| error("Missing Git handoff owner"))?;
            publication::verify_published(&checkpoint, task)?;
        } else if before["reason"] == "invocation_started" {
            publication::verify_invocation_owner(root, before)?;
        }
        return Ok(Progress::Unchanged);
    };
    let receipt: Receipt = json(raw.as_bytes())?;
    let old: Checkpoint =
        serde_json::from_value(before.clone()).map_err(|e| error(e.to_string()))?;
    let registry = maintenance::registry(root)?;
    let Some(task) = registry.find_task(&old.task_id) else {
        return Ok(Progress::Unchanged);
    };
    if old.id != id
        || receipt
            .binding
            .as_ref()
            .is_some_and(|binding| *binding != Binding::new(&old))
    {
        return Err(error(format!(
            "{CODE}: handoff does not match checkpoint {id}"
        )));
    }
    if receipt.claim != task.task_runtime.claim_id
        || receipt.from != old.source_revision
        || task.worktree_path() != Some(&old.worktree)
        || task.branch() != Some(&old.branch)
        || [
            "branch",
            "worktree",
            "source_hashes",
            "phase",
            "role",
            "decision_context",
        ]
        .iter()
        .any(|k| before[*k] != after[*k])
    {
        return Ok(Progress::Unchanged);
    }
    let path = Path::new(&old.worktree);
    // The preview projects the approved contract even if the scoped local
    // file was edited. Never finish a partial checkout over that third version.
    if git_state::task_sources(path, &old.task_id)?.1 != old.source_hashes {
        return Err(error(format!(
            "{CODE}: worker contract changed during Git handoff for checkpoint {id}"
        )));
    }
    let marker = path.join(".macc/repair-handoff.lock");
    let _reservation = if apply {
        crate::fs_lock::AdvisoryLock::acquire(
            &marker,
            std::time::Duration::ZERO,
            "verify retained handoff",
        )?
    } else {
        crate::fs_lock::AdvisoryLock::try_acquire_shared(&marker, "preview retained handoff")?
            .ok_or_else(|| checkout::deferred("retained handoff is being updated"))?
    };
    checkout::available(path, &old.branch)?;
    let head = crate::git::head_commit(path)?;
    if (head != receipt.from && head != receipt.to) || after["source_revision"] != head {
        return Ok(Progress::Unchanged);
    }
    let index = crate::git::worktree_index_tree(path)?;
    let mut tree = crate::git::worktree_content_tree(path)?;
    if head == receipt.to {
        return Ok(if index == receipt.index && tree == receipt.tree {
            Progress::Integrated(Proof {
                sha256: digest(raw.as_bytes()),
                tree: receipt.tree,
                index: receipt.index,
                claim: receipt.claim,
            })
        } else {
            Progress::Unchanged
        });
    }
    if index != receipt.original_index && index != receipt.index {
        return Ok(Progress::Unchanged);
    }
    if tree != receipt.tree {
        let Some(original) = receipt.original_tree.as_deref() else {
            return Ok(Progress::Unchanged);
        };
        // The target may delete a previously tracked path that is now
        // ignored. Check the real index view before switching to the target.
        if tree != original && !partial_checkout(path, original, &tree, &receipt.tree)? {
            return Ok(Progress::Unchanged);
        }
        // Include newly tracked files even when the previous checkout ignored them.
        tree = checkout::observed(path, &receipt.tree)?;
        if tree == original && index == receipt.original_index {
            return Ok(Progress::Unchanged); // Sync can redo the untouched checkout.
        }
        if tree != receipt.tree
            && (index != receipt.original_index
                || !partial_checkout(path, original, &tree, &receipt.tree)?)
        {
            return Ok(Progress::Unchanged);
        }
    }
    if !apply {
        return Ok(Progress::Pending);
    }
    let _capture = {
        let _guard = lock(root)?;
        let (db, _) = inspection::idle_checkpoint(root, id)?;
        let mut capture = reservation::Capture::start(root, &old.task_id)?;
        capture.reserve(root, &db, path)?;
        capture
    };
    let check = || -> Result<()> {
        checkout::available(path, &old.branch)?;
        if git(path, &["symbolic-ref", "--short", "HEAD"])? != old.branch
            || crate::git::head_commit(path)? != head
            || git(path, &["write-tree"])? != index
            || maintenance::registry(root)?.find_task(&old.task_id) != Some(task)
        {
            return Err(error("Git handoff ownership changed"));
        }
        Ok(())
    };
    if tree != receipt.tree {
        checkout::checkout_content(path, &tree, &receipt.tree, &head, id, check)?;
    }
    check()?;
    if checkout::observed(path, &receipt.tree)? != receipt.tree {
        return Err(error("Git handoff content changed before publication"));
    }
    report(root, &old.task_id, Step::CheckoutWritten);
    let _guard = lock(root)?;
    inspection::idle_checkpoint(root, id)?;
    check()?;
    if index != receipt.index {
        git(path, &["read-tree", &receipt.index])?;
    }
    git(
        path,
        &[
            "update-ref",
            &format!("refs/heads/{}", old.branch),
            &receipt.to,
            &head,
        ],
    )?;
    drop(_guard);
    report(root, &old.task_id, Step::CheckoutPublished);
    Ok(Progress::Pending)
}

/// Every path must exactly match one recorded endpoint, including mode and
/// deletion. A third version, even on an unrelated path, requires inspection.
fn partial_checkout(path: &Path, original: &str, current: &str, target: &str) -> Result<bool> {
    let changed = |base: &str| {
        git_state::git(
            path,
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                current,
            ],
        )
    };
    let old = changed(original)?;
    let new = changed(target)?;
    let modified: std::collections::BTreeSet<_> =
        old.split(|&b| b == 0).filter(|s| !s.is_empty()).collect();
    Ok(new.split(|&b| b == 0).all(|name| !modified.contains(name)))
}
