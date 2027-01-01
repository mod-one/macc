//! An OS capture lock protects a checkout. Only a bound invocation can also
//! exclude another checkout from a task's application resources.
use super::{checkpoints, db, leases, now, sql};
use crate::{coordinator::model::TaskRegistry, process_ownership::process_identity, Result};
use std::path::Path;

#[derive(Debug)]
pub(crate) enum Occupancy {
    Capture,
    Session { task: String, generation: i64 },
    Unverified,
}

impl Occupancy {
    pub(crate) fn holds_resources_for(&self, id: &str) -> bool {
        match self {
            Self::Capture => false,
            Self::Session { task, .. } => task == id,
            Self::Unverified => true,
        }
    }
}

pub(crate) fn inspect(
    root: &Path,
    path: &str,
    registry: &TaskRegistry,
) -> Result<Option<Occupancy>> {
    if !super::is_sqlite(root)? {
        return Ok(None);
    }
    let worker = Path::new(path);
    let canonical = worker.canonicalize().unwrap_or_else(|_| worker.to_owned());
    let (db, _) = db::readonly(root)?;
    // A generation must agree across the lease, logical session and request.
    // Read the acquisition receipt in this same SQLite snapshot. A legacy
    // row without a binding remains fenced until release or dead-owner expiry.
    let mut query = sql(db.prepare(
        "SELECT l.owner_process_id,l.process_identity,l.expires_at,l.fencing_counter,
                s.task_id,s.generation,s.status,r.request_id,
                (SELECT e.payload_json FROM session_events e
                 WHERE e.logical_session_id=l.logical_session_id
                 AND e.event_type IN ('session_reserved','session_reused')
                 ORDER BY e.rowid DESC LIMIT 1)
         FROM session_leases l LEFT JOIN logical_sessions s ON s.id=l.logical_session_id
         LEFT JOIN session_requests r ON r.request_id=l.owner_run_id
             AND r.logical_session_id=l.logical_session_id AND r.generation=l.fencing_counter
         WHERE l.owner_worktree_id IN (?1,?2)",
    ))?;
    let mut rows = sql(query.query(rusqlite::params![path, canonical.to_string_lossy()]))?;
    let mut result = None;
    while let Some(row) = sql(rows.next())? {
        let pid: i64 = sql(row.get(0))?;
        let expires: i64 = sql(row.get(2))?;
        if expires <= now() && leases::confirmed_absent(pid) {
            continue;
        }
        let generation: i64 = sql(row.get(3))?;
        let task: Option<String> = sql(row.get(4))?;
        let receipt = sql(row.get::<_, Option<String>>(8))?
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let Some((task, receipt)) = task.zip(receipt) else {
            return Ok(Some(Occupancy::Unverified));
        };
        let Some(owner) = registry.find_task(&task) else {
            return Ok(Some(Occupancy::Unverified));
        };
        if result.is_some()
            || generation <= 0
            || sql(row.get::<_, Option<i64>>(5))? != Some(generation)
            || sql(row.get::<_, Option<String>>(6))?.as_deref() != Some("active")
            || sql(row.get::<_, Option<String>>(7))?.is_none()
            || process_identity(pid) != Some(sql(row.get::<_, String>(1))?)
            || receipt["generation"] != generation
            || receipt["task"] != task
            || !owner.worktree_path().is_some_and(|p| {
                p == path || crate::coordinator::worktree_roles::same_path(Path::new(p), worker)
            })
            || owner
                .task_runtime
                .claim_id
                .as_deref()
                .is_none_or(str::is_empty)
            || receipt["assignment"] != checkpoints::capture::assignment(owner)
        {
            return Ok(Some(Occupancy::Unverified));
        }
        result = Some(Occupancy::Session { task, generation });
    }
    if result.is_none() && checkpoints::reservation::worker_busy(root, worker)? {
        return Ok(Some(Occupancy::Capture));
    }
    Ok(result)
}
