//! Hash outside the project lock. Apply repeats the full preview scan, then
//! rechecks the checkpoint, leases, ownership, contract and file identities.
use super::*;
use std::collections::BTreeMap;

pub(super) fn idle_checkpoint(root: &Path, id: &str) -> Result<(rusqlite::Connection, Checkpoint)> {
    let (db, a) = db::active(root)?;
    let previous = load(&db, id)?;
    if previous.project_id != a.project_id {
        return Err(error("Foreign checkpoint"));
    }
    let latest = latest(&db, &a.project_id, &previous.task_id, &previous.role)?;
    let Some(latest) = latest else {
        if let Some(task) = maintenance::registry(root)?.find_task(&previous.task_id) {
            maintenance::ensure_undelivered(task)?;
        }
        return Err(error("Checkpoint retired; preview is no longer valid"));
    };
    if latest.id != id {
        return Err(crate::MaccError::CheckpointSuperseded {
            id: id.into(),
            current_id: latest.id,
        });
    }
    super::lifecycle::idle(&db, &previous.worktree)?;
    Ok((db, previous))
}

pub(super) struct Inspection {
    pub previous: Checkpoint,
    pub context: context::Context,
    pub reviewed: Option<Value>,
    pub pending: Pending,
}

/// Own the reservations until publication commits or the operation aborts.
pub(super) struct Pending {
    capture: Option<reservation::Capture>,
    inputs: context::Inputs,
    stamps: BTreeMap<std::path::PathBuf, String>,
    version: (String, String),
}

fn version(db: &rusqlite::Connection, id: &str) -> Result<(String, String)> {
    sql(db.query_row(
        "SELECT content_sha256,validation_state FROM task_checkpoints WHERE id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ))
}

pub(super) fn scan(
    root: &Path,
    id: &str,
    applying: bool,
    mode: ReconcileMode<'_>,
) -> Result<Inspection> {
    let (previous, initial) = {
        let _guard = lock(root)?;
        let (db, previous) = idle_checkpoint(root, id)?;
        (previous, version(&db, id)?)
    };
    let inputs = context::inputs(root, &previous)?;
    let source = Path::new(&previous.worktree);
    let mut stamps = BTreeMap::new();
    let capture = if applying {
        let capture = {
            let _guard = lock(root)?;
            let (db, _) = idle_checkpoint(root, id)?;
            crate::session_store::leases::capture_idle(
                &db,
                &previous.worktree,
                Some(&previous.task_id),
            )?;
            let mut capture = reservation::Capture::start(root, &previous.task_id)?;
            for worker in [source, &inputs.target] {
                capture.reserve(root, &db, worker)?;
                stamps.insert(worker.to_owned(), String::new());
            }
            if let Some(repair) = &inputs.repair {
                capture.reserve(root, &db, &repair.source_worktree)?;
            }
            capture
        };
        // Stamp *both* checkouts before reading either tree.
        for (path, stamp) in &mut stamps {
            *stamp = git_state::stamp(path, inputs.repair.is_some(), None)?;
        }
        Some(capture)
    } else {
        None
    };
    let context = context::resolve(root, &previous, inputs.clone(), false)?;
    let reviewed = if mode == ReconcileMode::AuthorizedContract {
        if previous.worktree_dirty_digest != context.current.worktree_dirty_digest
            || previous.worktree_content_digest != context.current.worktree_content_digest
        {
            return Err(error("Retained worker bytes changed; preview and confirm the exact diff before contract reconciliation"));
        }
        let receipt = reviewed_contract::authorization(root, &previous, &context.current)?;
        Some(receipt.ok_or_else(|| {
            error("Reviewed checkpoint contract authorization changed; no reconciliation applied")
        })?)
    } else {
        None
    };
    Ok(Inspection {
        previous,
        context,
        reviewed,
        pending: Pending {
            capture,
            inputs,
            stamps,
            version: initial,
        },
    })
}

impl Pending {
    pub(super) fn publication(
        &self,
        root: &Path,
        id: &str,
        reviewed: Option<&Value>,
    ) -> Result<(AuthorityGuard, rusqlite::Connection)> {
        let inputs = &self.inputs;
        let mut guard = lock(root)?;
        let (db, fresh) = idle_checkpoint(root, id)?;
        if version(&db, id)? != self.version {
            return Err(error("Checkpoint changed during inspection; preview again"));
        }
        if self.capture.is_some() {
            crate::session_store::leases::capture_idle(&db, &fresh.worktree, Some(&fresh.task_id))?;
            let publication = guard.publication("checkpoint-apply");
            for (path, stamp) in &self.stamps {
                super::lifecycle::idle(&db, &path.to_string_lossy())?;
                if *stamp != git_state::stamp(path, inputs.repair.is_some(), Some(publication))? {
                    return Err(error(
                        "Reconciliation source changed during capture; preview again",
                    ));
                }
            }
            if let Some(repair) = &inputs.repair {
                super::lifecycle::idle(&db, &repair.source_worktree.to_string_lossy())?;
            }
            if context::inputs(root, &fresh)? != *inputs {
                return Err(error(
                    "Checkpoint binding changed during capture; preview again",
                ));
            }
            if let Some(receipt) = reviewed {
                let transition = crate::coordinator::decisions::reviewed_checkpoint_transition(
                    root,
                    &fresh.task_id,
                    fresh
                        .decision_context
                        .as_ref()
                        .ok_or_else(|| error("Missing previous decision"))?,
                    inputs
                        .decision_context
                        .as_ref()
                        .ok_or_else(|| error("Missing current decision"))?,
                )?;
                if transition.as_ref().map(|t| &t.receipt) != Some(receipt) {
                    return Err(error(
                        "Checkpoint authorization changed during capture; preview again",
                    ));
                }
            }
        }
        super::lifecycle::idle(&db, &inputs.target.to_string_lossy())?;
        Ok((guard, db))
    }
}

// A lease renewal changes the supervisor wakeup revision, but only a
// change of ownership or availability matters to automatic recovery.
fn retry_revision(mut revision: Value) -> Value {
    if let Some(rows) = revision.as_array_mut() {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            row.remove("heartbeat_at");
            row.remove("expires_at");
        }
    }
    revision
}

/// Only checkpoint publication consults the scoped contract owner. Keep its
/// revision separate from the Git and decision preview retry budgets.
pub(crate) fn retry_ownership(task: &crate::coordinator::model::Task) -> Option<String> {
    retry_worktree(task).map(crate::coordinator::scoped_prd::publication::ownership_revision)
}

fn retry_worktree(task: &crate::coordinator::model::Task) -> Option<&Path> {
    task.worktree_path()
        .or(task
            .task_runtime
            .last_worktree_path
            .as_deref()
            .filter(|p| !p.is_empty()))
        .map(Path::new)
}

/// Only for retry accounting. Never authorizes a checkpoint transition.
pub(crate) fn retry_inputs(root: &Path, task: &crate::coordinator::model::Task) -> String {
    let path = retry_worktree(task);
    let stamp = path.and_then(|path| git_state::stamp(path, false, None).ok());
    let contract = path
        .and_then(|path| std::fs::read(path.join(crate::coordinator::scoped_prd::NAME)).ok())
        .map(|bytes| digest(&bytes));
    let checkpoint = revision(root, std::slice::from_ref(&task.id))
        .ok()
        .map(retry_revision);
    crate::coordinator::decisions::digest(&json!([
        task.worktree_path(),
        task.branch(),
        task.task_runtime.last_branch,
        task.task_runtime
            .extra
            .get("decision_context")
            .map(|c| &c["phase"]),
        path,
        task.task_runtime.claim_id,
        task.task_runtime.current_phase,
        stamp,
        contract,
        checkpoint
    ]))
}

#[cfg(test)]
mod tests;
