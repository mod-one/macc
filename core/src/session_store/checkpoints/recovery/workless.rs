//! Retire checkpoints that hold no retained work, so an unassigned task restarts
//! on its current contract instead of refreshing a stale, empty invocation.
use super::*;

/// `revision` is already part of the reference branch: it adds no task work.
fn integrated(root: &Path, revision: &str, reference: &str) -> bool {
    !revision.is_empty()
        && crate::session_store::checkpoints::git_state::evidence_command()
            .arg("-C")
            .arg(root)
            .args(["merge-base", "--is-ancestor", revision, reference])
            .status()
            .is_ok_and(|s| s.success())
}

/// The checkpoint's worker holds nothing for this task beyond the reference:
/// it is gone, reassigned (its content then belongs to that task), or clean on
/// an integrated commit.
fn worker_holds_nothing(
    root: &Path,
    worker: &Path,
    task: &str,
    reference: &str,
    registry: &crate::coordinator::model::TaskRegistry,
) -> Result<bool> {
    if !worker.exists() {
        return Ok(true);
    }
    let canonical = worker.canonicalize().map_err(|e| error(e.to_string()))?;
    if registry.tasks.iter().any(|other| {
        other.id != task
            && other
                .worktree_path()
                .is_some_and(|p| root.join(p).canonicalize().is_ok_and(|p| p == canonical))
    }) {
        return Ok(true);
    }
    let Ok(head) = git_state::text(worker, &["rev-parse", "HEAD"]) else {
        return Ok(false);
    };
    Ok(git_state::text(
        worker,
        &["status", "--porcelain", "--untracked-files=normal"],
    )
    .is_ok_and(|status| status.trim().is_empty())
        && integrated(root, &head, reference))
}

/// Retire every checkpoint of `task_id` when the task has no worker assignment
/// and none of its checkpoints captured work beyond the reference branch.
/// History is kept (state `retired` plus an event); nothing is accepted.
/// Returns true when the task has checkpoints and all of them are retired, now
/// or earlier: there is no execution context left to refresh. With `apply`
/// false nothing is written; the result says whether retirement would apply.
pub(super) fn retire(root: &Path, task_id: &str, apply: bool) -> Result<bool> {
    let registry = maintenance::registry(root)?;
    let Some(task) = registry.find_task(task_id) else {
        return Ok(false);
    };
    if maintenance::delivered(task)
        || task.worktree_path().is_some()
        || task
            .task_runtime
            .pid
            .is_some_and(crate::coordinator::helpers::is_pid_running)
    {
        return Ok(false);
    }
    let paths = crate::ProjectPaths::from_root(root);
    let config = if paths.config_path.exists() {
        crate::load_canonical_config(&paths.config_path)?
    } else {
        crate::config::CanonicalConfig::default()
    };
    let reference =
        crate::config::CoordinatorConfigResolved::resolve(config.automation.coordinator.as_ref())
            .reference_branch;
    let _guard = lock(root)?;
    let (mut db, a) = db::active(root)?;
    if !ready(&db)? {
        return Ok(false);
    }
    let ids: Vec<String> = {
        let mut q = sql(db.prepare(
            "SELECT id FROM task_checkpoints WHERE project_id=?1 AND task_id=?2 AND validation_state!='retired'",
        ))?;
        let rows = sql(q.query_map(rusqlite::params![a.project_id, task_id], |r| {
            r.get::<_, String>(0)
        }))?;
        rows.map(sql).collect::<Result<_>>()?
    };
    if ids.is_empty() {
        let retired: i64 = sql(db.query_row(
            "SELECT COUNT(*) FROM task_checkpoints WHERE project_id=?1 AND task_id=?2",
            rusqlite::params![a.project_id, task_id],
            |r| r.get(0),
        ))?;
        return Ok(retired > 0);
    }
    for id in &ids {
        let c = load(&db, id)?;
        if c.role == "merge_fix"
            || !c.changed_files.is_empty()
            || !integrated(root, &c.source_revision, &reference)
            || !worker_holds_nothing(root, Path::new(&c.worktree), task_id, &reference, &registry)?
        {
            return Ok(false);
        }
    }
    if !apply {
        return Ok(true);
    }
    let tx = sql(db.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let mut count = 0;
    for id in &ids {
        count += sql(tx.execute(
            "UPDATE task_checkpoints SET validation_state='retired' WHERE id=?1 AND validation_state!='retired'",
            [id],
        ))?;
    }
    db::event(
        &tx,
        task_id,
        "checkpoints_retired",
        json!({"reason":"Task has no worker assignment and its checkpoints hold no work beyond the reference branch; it restarts on the current contract","reference":reference,"checkpoints":ids,"count":count}),
    )?;
    sql(tx.commit())?;
    tracing::info!(code=CODE,task_id=%task_id,count,"Retired checkpoints without retained work");
    Ok(true)
}
