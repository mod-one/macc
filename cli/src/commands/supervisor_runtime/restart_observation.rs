//! Recovery means observed coordinator progress, not successful launcher creation.
use coordinator_readiness::RecoveryProgress;
use macc_core::coordinator::model::TaskRegistry;
use macc_core::coordinator_storage::{
    CoordinatorRun, CoordinatorStoragePaths, EventQuery, SqliteStorage,
};
use macc_core::service::coordinator_readiness::{performer_started, ready_child};
use macc_core::service::{coordinator::ManagedLaunch, coordinator_readiness};
use macc_core::{MaccError, ProjectPaths, Result};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

/// A native phase can reuse the previous dev claim. Read the actual launch
/// receipt rather than changing the owner of the retained worktree.
fn dispatched(storage: &SqliteStorage, run: &CoordinatorRun, id: &str) -> Result<bool> {
    for kind in ["phase_dispatched", "task_dispatched"] {
        let mut found = false;
        storage.scan_events_newest_first(
            EventQuery {
                task_id: Some(id),
                event_type: Some(kind),
                ..Default::default()
            },
            |event| {
                if event.source == "coordinator:native"
                    && event.status == "started"
                    && event.run_id.as_deref() == Some(run.run_id.as_str())
                    && event.coordinator_epoch == Some(run.epoch)
                {
                    found = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            },
        )?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resumed(
    run: &CoordinatorRun,
    old_run: &str,
    registry: &TaskRegistry,
    ids: &[String],
    storage: &SqliteStorage,
) -> Result<bool> {
    if run.run_id == old_run {
        return Ok(false);
    }
    // Check the whole selected set before accepting progress, a terminal
    // result or the temporary E902 left by a previous invocation.
    let roots = ids.iter().filter_map(|id| registry.find_task(id));
    let mut pending = false;
    let mut failures = Vec::new();
    for task in roots.clone().filter(|task| task.state == "blocked") {
        let rt = &task.task_runtime;
        if rt.run_id.as_deref() == Some(old_run)
            && rt.last_error_code.as_deref() == Some("E902")
            && rt.extra.contains_key("decision_context")
            // A native attempt can fail while retaining the old dev claim.
            && !dispatched(storage, run, &task.id)?
        {
            pending = true;
            continue;
        }
        let reason = rt
            .last_error_message
            .as_deref()
            .or(rt.last_error.as_deref())
            .or(rt.last_error_code.as_deref())
            .unwrap_or("inspect task evidence");
        failures.push(format!("{}: {reason}", task.id));
    }
    if !failures.is_empty() {
        failures.sort_unstable();
        return Err(MaccError::Validation(format!(
            "Coordinator restart {} reblocked {}",
            run.run_id,
            failures.join("; ")
        )));
    }
    if matches!(
        run.status.as_str(),
        "blocked" | "failed" | "crashed" | "stopped_by_user" | "stopped"
    ) {
        return Err(MaccError::Validation(format!(
            "Coordinator restart {} stopped ({}): {}",
            run.run_id,
            run.status,
            run.stop_reason
                .as_deref()
                .unwrap_or("inspect coordinator logs")
        )));
    }
    if pending {
        return Ok(false);
    }
    if matches!(run.status.as_str(), "success" | "completed") {
        return Ok(true);
    }
    // Siblings may be queued behind the concurrency limit. A reservation
    // alone is insufficient even when stamped with this run and epoch.
    for task in roots {
        if matches!(task.state.as_str(), "claimed" | "in_progress")
            && performer_started(task, &run.run_id, run.epoch)
        {
            return Ok(true);
        }
        if matches!(
            task.state.as_str(),
            "in_progress"
                | "implemented"
                | "testing"
                | "reviewing"
                | "changes_requested"
                | "pr_open"
                | "queued"
                | "merged"
        ) && dispatched(storage, run, &task.id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The readiness file is a boundary inside a restart, not a new deadline.
/// Read the launcher's child from the managed session before it can publish
/// readiness, then require the same run and epoch for execution evidence.
pub async fn wait(
    paths: &ProjectPaths,
    policy: &super::StopPolicy,
    old_run: &str,
    launch: &ManagedLaunch,
    ids: &[String],
    window: Duration,
    on_ready: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let storage = SqliteStorage::read_only(CoordinatorStoragePaths::from_project_paths(paths));
    let launcher = launch.group.leader;
    let mut progress = RecoveryProgress::new(window, launch.preparation_timeout);
    let mut observed_since = None;
    let mut on_ready = Some(on_ready);
    let mut child = None;
    let mut confirming = false;
    loop {
        if policy.requested(paths)? {
            return Err(MaccError::Validation(
                "Operator stopped coordinator during restart observation".into(),
            ));
        }
        let ready = if child.is_some() {
            child
        } else if coordinator_readiness::managed_ready(paths, launch)? {
            ready_child(paths, launcher)
        } else {
            None
        };
        let current = match storage.get_latest_coordinator_run()? {
            Some(run)
                if run.run_id != old_run
                    && progress.sample(paths, launch, &run, Some(ids))?
                    && ready == Some(run.pid) =>
            {
                Some(run)
            }
            _ => None,
        };
        // Do not interpret the retained registry as a fresh failure before
        // startup recovery has finished publishing it.
        if let Some(run) = current {
            if let Some(publish) = on_ready.take() {
                child = Some(run.pid);
                publish()?;
            }
            if resumed(&run, old_run, &storage.load_registry()?, ids, &storage)? {
                // A live sample pins the run/epoch for all subsequent polls.
                let since = observed_since.get_or_insert_with(Instant::now);
                if matches!(run.status.as_str(), "success" | "completed")
                    || since.elapsed() >= Duration::from_secs(1)
                {
                    return Ok(());
                }
            } else {
                observed_since = None;
            }
        } else {
            observed_since = None;
        }
        if launch.started.elapsed() >= progress.deadline() {
            // A publication may have raced the first deadline sample. Take a
            // fresh observation of the same launcher, receipt, tick and run.
            if !confirming {
                confirming = true;
                continue;
            }
            if !launch.group.is_running()? {
                coordinator_readiness::managed_ready(paths, launch)?;
                return Err(coordinator_readiness::startup_error(
                    paths,
                    launcher,
                    "Coordinator restart stopped, task resumption was not observed",
                ));
            }
            if child.is_none() {
                return Err(coordinator_readiness::startup_error(
                    paths,
                    launcher,
                    &format!(
                        "Coordinator readiness timed out after {} seconds",
                        launch.started.elapsed().as_secs()
                    ),
                ));
            }
            return Err(MaccError::Validation("Coordinator restart requested, but task resumption was not observed; inspect the new run and retained worktrees before retrying".into()));
        }
        confirming = false;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests;
