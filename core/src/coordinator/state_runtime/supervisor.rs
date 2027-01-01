//! Reclaim dead workers before the supervisor selects repair roots. A live
//! coordinator owns recovery during startup and normal operation.
use super::{
    cleanup_dead_runtime_tasks_in_typed_registry, is_pid_running, now_iso_coordinator,
    RuntimeStatus,
};
use crate::{
    coordinator::managed_command_registry,
    coordinator_storage::{CoordinatorReader, CoordinatorRun},
    ProjectPaths, Result,
};

fn stopped(paths: &ProjectPaths, reader: &CoordinatorReader) -> Result<Option<CoordinatorRun>> {
    if managed_command_registry::list_managed_commands(paths)?
        .iter()
        .any(|r| is_pid_running(r.pid.into()))
    {
        return Ok(None);
    }
    let run = reader.sqlite.get_latest_coordinator_run()?;
    Ok(run.filter(|r| {
        matches!(
            r.status.as_str(),
            "failed" | "blocked" | "crashed" | "running" | "draining"
        ) && !is_pid_running(r.pid)
    }))
}

pub fn reconcile_stopped_workers(paths: &ProjectPaths, grace: i64) -> Result<usize> {
    let reader = CoordinatorReader::for_project(paths)?;
    if !reader.uses_sqlite() {
        return Ok(0);
    }
    let Some(run) = stopped(paths, &reader)? else {
        return Ok(0);
    };
    let mut before = reader.saved_registry()?;
    before.tasks.retain(|task| {
        let rt = &task.task_runtime;
        task.is_active()
            && task.runtime_status() == RuntimeStatus::Running
            && rt.run_id.as_deref() == Some(run.run_id.as_str())
            && rt.coordinator_epoch == Some(run.epoch)
            && rt.claim_id.as_ref().is_some_and(|id| !id.is_empty())
    });
    if before.tasks.is_empty() {
        return Ok(0);
    }
    // Preserve results which arrived after the coordinator stopped accepting IPC.
    crate::coordinator_storage::performer_outbox::drain(&paths.root)?;
    let mut recovered = before.clone();
    if cleanup_dead_runtime_tasks_in_typed_registry(
        &mut recovered,
        "supervisor-startup",
        grace,
        None,
        Some(&paths.root),
    )? == 0
    {
        return Ok(0);
    }
    // Serialize the short publication with managed launches, never the Git scan.
    let Some(_guard) = crate::fs_lock::AdvisoryLock::try_acquire(
        &paths.macc_dir.join("state/supervisor-intervention.lock"),
        "supervisor worker recovery",
    )?
    else {
        return Ok(0);
    };
    if !stopped(paths, &reader)?
        .is_some_and(|r| r.run_id == run.run_id && r.epoch == run.epoch && r.pid == run.pid)
    {
        return Ok(0);
    }
    reader.edit_tasks(|live| {
        let mut count = 0;
        for old in &before.tasks {
            let Some(next) = recovered
                .find_task(&old.id)
                .filter(|task| task.runtime_status() == RuntimeStatus::Stale)
            else {
                continue;
            };
            if let Some(task) = live.find_task_mut(&old.id).filter(|t| *t == old) {
                *task = next.clone();
                count += 1;
            }
        }
        if count > 0 {
            let now = now_iso_coordinator();
            live.recompute_resource_locks(&now);
            live.set_updated_at(now);
        }
        Ok(count)
    })
}
