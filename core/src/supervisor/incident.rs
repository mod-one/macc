//! Canonical incident detection shared by the supervisor and its clients.
use crate::coordinator::model::Task;
use crate::coordinator_storage::{
    CoordinatorStorage, CoordinatorStoragePaths, JsonStorage, SqliteStorage,
};
use crate::{ProjectPaths, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    pub id: String,
    pub run_id: String,
    pub epoch: i64,
    pub reason: String,
    pub tasks: Vec<Task>,
    pub recent_events: Vec<Value>,
    /// Status of the run the incident belongs to (`failed`, `crashed`,
    /// `blocked`…); `crashed` also covers a `running` run whose engine died.
    #[serde(default)]
    pub run_status: Option<String>,
    /// Tasks the stopped run left parked on a retained worktree it will not
    /// resume (see [`parked_retained_worktree`]). Diagnostic context only:
    /// they are never repair roots, so they stay out of `tasks`.
    #[serde(default)]
    pub parked_tasks: Vec<Task>,
}

/// Workflow states in which a task is between phases (test, review, fix,
/// merge): the coordinator resumes the pending phase by itself when it runs.
pub fn in_flight_phase(task: &Task) -> bool {
    matches!(
        task.state.as_str(),
        "testing" | "reviewing" | "changes_requested" | "pr_open" | "queued"
    )
}

/// True when restarting the coordinator is the whole recovery: the engine
/// failed or crashed while every incident task was between phases, so no
/// task failed and no source repair is needed — the restarted run resumes
/// their pending test, review, fix or merge. (A review finding is handled by
/// the fix phase the run schedules, not by the supervisor.)
pub fn resumable_by_restart(incident: &Incident) -> bool {
    matches!(incident.run_status.as_deref(), Some("failed" | "crashed"))
        && !incident.tasks.is_empty()
        && incident.tasks.iter().all(in_flight_phase)
}

/// Dependency blocks are repaired through their root. Human decisions remain external.
/// A task left between phases (testing, reviewing…) by a stopped engine is
/// part of the incident too: it is what the restarted run must resume.
pub fn repair_candidate(task: &Task) -> bool {
    if task.manual_review_held() {
        return false;
    }
    let requeued_owner = task.state == "todo"
        && task.task_runtime.last_error_code.as_deref() == Some("E903")
        && crate::coordinator::phase_diagnostics::decision_wait_id(task).is_some()
        && task
            .task_runtime
            .extra
            .get("decision_wait_owner")
            .and_then(Value::as_str)
            == Some(task.id.as_str());
    (requeued_owner
        || matches!(
            task.state.as_str(),
            "blocked" | "failed" | "claimed" | "in_progress"
        )
        || in_flight_phase(task))
        && task.task_runtime.last_error_code.as_deref() != Some("E905")
        && !task.is_human_approval_gate()
        && task.blocked_on_external.is_none()
}

/// A `todo` task that still holds a worktree no dispatch rule will resume.
///
/// The selector parks it ("worktree attached, not resumable") and, since it is
/// neither active nor blocked, no recovery path reports it: a run can stop with
/// this task as its only unfinished work. It is diagnosable, not repairable —
/// the cause is a missing resume authorization, not application source.
pub fn parked_retained_worktree(task: &Task) -> bool {
    task.state == "todo"
        && task.has_worktree_attached()
        && !task.is_awaiting_same_worktree_retry()
        && !task.is_human_approval_gate()
        && task.blocked_on_external.is_none()
}

/// An explicit PRD prerequisite may be diagnosed for a resume check without becoming repairable.
pub fn diagnostic_candidate(task: &Task) -> bool {
    if task.manual_review_held() {
        return false;
    }
    repair_candidate(task)
        || (task.state == "blocked"
            && !task.is_human_approval_gate()
            && task.task_runtime.last_error_code.as_deref() == Some("E904")
            && task
                .blocked_on_external
                .as_ref()
                .is_some_and(|b| b.source == crate::coordinator::model::ExternalBlockSource::Prd))
}

pub fn inspect(paths: &ProjectPaths) -> Result<Option<Incident>> {
    inspect_with_config(paths, None)
}

pub fn inspect_with_config(
    paths: &ProjectPaths,
    config: Option<&crate::config::CoordinatorConfig>,
) -> Result<Option<Incident>> {
    inspect_with_retained_roots(paths, config, |_| Ok(vec![]))
}

/// Keep a verified publication visible while its original worker is already queued.
pub fn inspect_with_retained_roots(
    paths: &ProjectPaths,
    config: Option<&crate::config::CoordinatorConfig>,
    retained: impl FnOnce(&str) -> Result<Vec<String>>,
) -> Result<Option<Incident>> {
    let mut storage_paths = CoordinatorStoragePaths::from_project_paths(paths);
    if let Some(registry) = config.and_then(|c| c.task_registry_file.as_ref()) {
        storage_paths.registry_json_path = paths.root.join(registry);
    }
    let json_mode = config.and_then(|c| c.storage_mode.as_deref()) == Some("json");
    let sqlite_exists = storage_paths.sqlite_path.exists();
    let sqlite = SqliteStorage::new(storage_paths.clone());
    let run = if sqlite_exists {
        sqlite.get_latest_coordinator_run()?
    } else {
        None
    };
    let (registry, events) = if !json_mode && sqlite_exists && sqlite.has_snapshot_data()? {
        (sqlite.load_registry()?, sqlite.load_recent_events(60)?)
    } else {
        let snapshot = JsonStorage::new(storage_paths).load_snapshot()?;
        (snapshot.registry, snapshot.events)
    };
    if run.as_ref().is_some_and(|r| {
        matches!(
            r.status.as_str(),
            "stopped" | "stopped_by_user" | "completed" | "success"
        )
    }) {
        return Ok(None);
    }
    let retained = match &run {
        Some(r) if matches!(r.status.as_str(), "blocked" | "failed" | "crashed") => {
            retained(&format!("{}-{}", r.run_id, r.epoch))?
        }
        _ => vec![],
    };
    let terminal_failure = run
        .as_ref()
        .is_some_and(|r| matches!(r.status.as_str(), "blocked" | "failed" | "crashed"));
    let crashed = run.as_ref().is_some_and(|r| {
        matches!(r.status.as_str(), "running" | "draining")
            && !crate::coordinator::helpers::is_pid_running(r.pid)
    });
    let waits = crate::coordinator::wait_attribution::DecisionWaits::new(&registry);
    let tasks: Vec<_> = registry
        .tasks
        .iter()
        .filter(|task| !waits.is_consumer(task))
        .map(|task| waits.reported_task(task))
        .filter(|task| {
            diagnostic_candidate(task)
                || (task.state == "todo"
                    && retained.contains(&task.id)
                    && !task.is_human_approval_gate())
                || (crate::coordinator::scoped_prd::requeued(task)
                    && run.as_ref().is_some_and(|r| {
                        task.task_runtime.run_id.as_deref() == Some(r.run_id.as_str())
                            && task.task_runtime.coordinator_epoch == Some(r.epoch)
                    }))
        })
        .map(|task| task.into_owned())
        .collect();
    // Only a stopped run is known to have left them parked: a live engine may
    // still be about to claim or re-arm them.
    let parked_tasks: Vec<Task> = if terminal_failure || crashed {
        registry
            .tasks
            .iter()
            .filter(|task| parked_retained_worktree(task))
            .filter(|task| !tasks.iter().any(|t| t.id == task.id))
            .cloned()
            .collect()
    } else {
        vec![]
    };
    // A terminal block consisting only of protected gates is an operator decision.
    if tasks.is_empty()
        && parked_tasks.is_empty()
        && run.as_ref().is_some_and(|r| r.status == "blocked")
    {
        return Ok(None);
    }
    if !terminal_failure && !crashed && tasks.is_empty() {
        return Ok(None);
    }
    // A running engine owns its worktrees. Intervention waits for it to exit.
    if run.as_ref().is_some_and(|r| {
        crate::coordinator::helpers::is_pid_running(r.pid)
            && matches!(r.status.as_str(), "running" | "draining")
    }) {
        return Ok(None);
    }
    let run_status = run.as_ref().map(|r| r.status.clone());
    let run_id = run
        .as_ref()
        .map(|r| r.run_id.clone())
        .unwrap_or_else(|| "legacy".into());
    let epoch = run.as_ref().map(|r| r.epoch).unwrap_or(0);
    let reason = run
        .and_then(|r| r.stop_reason)
        .unwrap_or_else(|| "Coordinator stopped with unfinished tasks".into());
    let recent_events = events
        .iter()
        .rev()
        .take(60)
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect();
    Ok(Some(Incident {
        id: format!("{}-{}", run_id, epoch),
        run_id,
        epoch,
        reason,
        tasks,
        recent_events,
        run_status: if crashed {
            Some("crashed".into())
        } else {
            run_status
        },
        parked_tasks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator_storage::{CoordinatorRun, CoordinatorSnapshot};
    #[test]
    fn sqlite_only_blocked_preconditions_are_incidents() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(temp.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = CoordinatorSnapshot::empty();
        snapshot.registry.tasks = vec![Task {
            id: "root".into(),
            state: "blocked".into(),
            ..Task::default()
        }];
        snapshot.registry.tasks[0].task_runtime.unmet_preconditions =
            vec!["schema migration".into()];
        db.save_snapshot(&snapshot).unwrap();
        db.upsert_coordinator_run(&CoordinatorRun {
            run_id: "run-test".into(),
            pid: 99999999,
            hostname: "test".into(),
            started_at: "2026-10-03T00:00:00Z".into(),
            last_tick_at: None,
            stopped_at: None,
            status: "blocked".into(),
            epoch: 4,
            version: "test".into(),
            stop_reason: Some("blocked".into()),
        })
        .unwrap();
        let incident = inspect(&paths).unwrap().unwrap();
        assert_eq!(incident.epoch, 4);
        assert_eq!(
            incident.tasks[0].task_runtime.unmet_preconditions,
            vec!["schema migration"]
        );
        assert!(!paths
            .root
            .join(".macc/automation/task/task_registry.json")
            .exists());
    }
    fn failed_run_with(state: &str) -> (tempfile::TempDir, ProjectPaths) {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(temp.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = CoordinatorSnapshot::empty();
        snapshot.registry.tasks = vec![
            Task {
                id: "L4L-BASELINE-001".into(),
                state: state.into(),
                ..Task::default()
            },
            Task {
                id: "L4L-NEXT-001".into(),
                state: "todo".into(),
                ..Task::default()
            },
        ];
        db.save_snapshot(&snapshot).unwrap();
        db.upsert_coordinator_run(&CoordinatorRun {
            run_id: "queue-1".into(),
            pid: 99999999,
            hostname: "test".into(),
            started_at: "2026-10-14T13:49:00Z".into(),
            last_tick_at: None,
            stopped_at: Some("2026-10-14T14:30:10Z".into()),
            status: "failed".into(),
            epoch: 1,
            version: "test".into(),
            stop_reason: Some(
                "Coordinator error [invalid_transition]: Invalid coordinator FSM transition: from=testing event=ReviewChangesRequested".into(),
            ),
        })
        .unwrap();
        (temp, paths)
    }

    #[test]
    fn a_task_left_in_testing_by_a_failed_engine_is_part_of_the_incident() {
        let (_temp, paths) = failed_run_with("testing");
        let incident = inspect(&paths).unwrap().unwrap();
        assert_eq!(incident.tasks.len(), 1);
        assert_eq!(incident.tasks[0].id, "L4L-BASELINE-001");
        assert_eq!(incident.run_status.as_deref(), Some("failed"));
        assert!(resumable_by_restart(&incident));
    }

    #[test]
    fn a_blocked_root_needs_more_than_a_restart() {
        let (_temp, paths) = failed_run_with("blocked");
        let incident = inspect(&paths).unwrap().unwrap();
        assert_eq!(incident.tasks[0].id, "L4L-BASELINE-001");
        assert!(!resumable_by_restart(&incident));
    }

    #[test]
    fn a_stopped_run_reports_tasks_parked_on_an_unresumable_worktree() {
        let (_temp, paths) = failed_run_with("todo");
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = db.load_snapshot().unwrap();
        let worktree = serde_json::json!({"worktree_path":"/w/parked","branch":"ai/parked"});
        let parked: Task = serde_json::from_value(serde_json::json!({
            "id":"PARKED","state":"todo","worktree":worktree,
            "task_runtime":{"status":"idle"}
        }))
        .unwrap();
        let queued: Task = serde_json::from_value(serde_json::json!({
            "id":"QUEUED","state":"todo","worktree":worktree,
            "task_runtime":{"status":"failed"}
        }))
        .unwrap();
        assert!(parked_retained_worktree(&parked));
        assert!(
            !parked_retained_worktree(&queued),
            "queued for same-worktree retry"
        );
        snapshot.registry.tasks = vec![parked, queued];
        db.save_snapshot(&snapshot).unwrap();

        let incident = inspect(&paths)
            .unwrap()
            .expect("parked work is an incident");
        assert!(
            incident.tasks.is_empty(),
            "parked tasks are never repair roots"
        );
        let ids: Vec<_> = incident
            .parked_tasks
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, ["PARKED"]);
    }

    #[test]
    fn excludes_dependency_blocks_and_human_gates() {
        let mut task = Task {
            state: "blocked".into(),
            ..Task::default()
        };
        assert!(repair_candidate(&task));
        task.task_runtime.last_error_code = Some("E905".into());
        assert!(!repair_candidate(&task));
        task.task_runtime.last_error_code = None;
        task.gate =
            Some(serde_json::from_value(serde_json::json!({"kind":"human_approval"})).unwrap());
        assert!(!repair_candidate(&task));
    }
}
