//! Registry identifiers and read-only kernel observations for coordinator ps.
use crate::coordinator::{model::TaskRegistry, state_runtime::find_orphaned_pids_local};
use crate::process_ownership::launched_group::{observe_performer, ProcessObservation};
use crate::Result;
use chrono::{DateTime, Utc};
use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PsProcessEntry {
    pub task_id: String,
    pub claim_id: Option<String>,
    pub session_id: Option<String>,
    pub tool: String,
    pub pid: Option<i64>,
    pub pgid: Option<i64>,
    pub status: String,
    pub heartbeat: String,
    pub worktree: String,
}

pub(super) fn snapshot(root: &Path, registry: &TaskRegistry) -> Result<Vec<PsProcessEntry>> {
    let now = Utc::now();
    let mut processes = Vec::new();
    let mut registered = Vec::new();
    for task in &registry.tasks {
        let rt = &task.task_runtime;
        let pid = task.runtime_pid().filter(|pid| *pid > 0);
        if pid.is_none() && !task.is_active() {
            continue;
        }
        let age = rt
            .last_heartbeat
            .as_deref()
            .and_then(|ts| ts.parse::<DateTime<Utc>>().ok())
            .map(|ts| (now.timestamp() - ts.timestamp()).max(0));
        let (status, pgid) = match pid {
            None => ("none", None),
            Some(pid) => {
                registered.push(pid);
                match observe_performer(pid, rt.performer_group.as_ref()) {
                    ProcessObservation::Live { pgid }
                        if rt.performer_group.is_none()
                            && rt.process_group_id.is_some_and(|id| id > 0 && id != pgid) =>
                    {
                        ("unknown", None)
                    }
                    ProcessObservation::Live { pgid } => {
                        let status = if age.is_some_and(|s| s > 180) {
                            "stale"
                        } else {
                            "alive"
                        };
                        (status, Some(pgid))
                    }
                    ProcessObservation::Exited => ("dead", None),
                    ProcessObservation::Unknown => ("unknown", None),
                }
            }
        };
        processes.push(PsProcessEntry {
            task_id: task.id.clone(),
            claim_id: rt.claim_id.clone().filter(|id| !id.is_empty()),
            session_id: rt.active_session_id.clone().filter(|id| !id.is_empty()),
            tool: task.tool.clone().unwrap_or_else(|| "-".into()),
            pid,
            pgid,
            status: status.into(),
            heartbeat: age.map_or_else(|| "none".into(), |s| format!("{s}s ago")),
            worktree: task.worktree_path().unwrap_or("-").into(),
        });
    }

    for pid in find_orphaned_pids_local(root, &registered)? {
        let ProcessObservation::Live { pgid } = observe_performer(pid, None) else {
            continue;
        };
        processes.push(PsProcessEntry {
            task_id: "-".into(),
            claim_id: None,
            session_id: None,
            tool: "-".into(),
            pid: Some(pid),
            pgid: Some(pgid),
            status: "orphaned".into(),
            heartbeat: "none".into(),
            worktree: "-".into(),
        });
    }
    Ok(processes)
}
