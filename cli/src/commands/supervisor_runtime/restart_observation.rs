//! Recovery means observed coordinator progress, not successful launcher creation.
use macc_core::coordinator::{model::TaskRegistry, tick_progress};
use macc_core::coordinator_storage::{
    CoordinatorRun, CoordinatorStoragePaths, EventQuery, SqliteStorage,
};
use macc_core::service::coordinator_readiness::{performer_started, ready_child};
use macc_core::{MaccError, ProjectPaths, Result};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use tick_progress::recovery::{Step, MAX_WINDOWS};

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

/// Extend only for new work on selected tasks. Preserve a monotonic hard
/// deadline even if the wall clock changes or the engine enters another stage.
/// Milestones cannot satisfy the dispatch checks in `resumed`.
struct RecoveryProgress {
    seen: std::collections::BTreeMap<String, Step>,
    window: Duration,
    deadline: Duration,
}

impl RecoveryProgress {
    fn new(window: Duration) -> Self {
        Self {
            seen: Default::default(),
            window,
            deadline: window,
        }
    }

    fn observe(
        &mut self,
        elapsed: Duration,
        now_ms: i64,
        run: &CoordinatorRun,
        tick: &tick_progress::TickProgress,
        ids: &[String],
    ) {
        if !tick.matches_run(run) || !matches!(run.status.as_str(), "running" | "draining") {
            return;
        }
        for (id, m) in tick.milestones(now_ms) {
            if !ids.iter().any(|target| target == id)
                || self.seen.get(id).is_some_and(|seen| *seen >= m.step)
            {
                continue;
            }
            self.seen.insert(id.into(), m.step);
            // Credit the time of publication, never the time of discovery.
            let age = Duration::from_millis(now_ms.saturating_sub(m.at_ms) as u64);
            if age >= self.window || elapsed.saturating_sub(age) > self.deadline {
                continue;
            }
            let extended = elapsed.saturating_add(self.window - age);
            self.deadline = self
                .deadline
                .max(extended.min(self.window.saturating_mul(MAX_WINDOWS)));
        }
    }
}

pub async fn wait(
    paths: &ProjectPaths,
    policy: &super::StopPolicy,
    old_run: &str,
    launcher: i32,
    ids: &[String],
    timeout: Duration,
) -> Result<()> {
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(paths));
    let child = ready_child(paths, launcher).ok_or_else(|| {
        MaccError::Validation(format!(
            "Cannot verify coordinator restart for launcher {launcher}: missing child identity"
        ))
    })?;
    let started = Instant::now();
    let mut progress = RecoveryProgress::new(timeout);
    let mut observed_since = None;
    loop {
        if policy.requested(paths)? {
            return Err(MaccError::Validation(
                "Operator stopped coordinator during restart observation".into(),
            ));
        }
        let current = storage
            .get_latest_coordinator_run()?
            .filter(|run| run.pid == child);
        if let Some(run) = current {
            let registry = storage.load_registry()?;
            if resumed(&run, old_run, &registry, ids, &storage)? {
                let (epoch, since) =
                    observed_since.get_or_insert_with(|| (run.epoch, Instant::now()));
                if *epoch != run.epoch {
                    *epoch = run.epoch;
                    *since = Instant::now();
                }
                if matches!(run.status.as_str(), "success" | "completed")
                    || since.elapsed() >= Duration::from_secs(1)
                {
                    return Ok(());
                }
            } else {
                observed_since = None;
                if run.run_id != old_run {
                    if let Some(tick) = tick_progress::read(&paths.root)? {
                        progress.observe(
                            started.elapsed(),
                            chrono::Utc::now().timestamp_millis(),
                            &run,
                            &tick,
                            ids,
                        );
                    }
                }
            }
        } else {
            observed_since = None;
        }
        if started.elapsed() >= progress.deadline {
            return Err(MaccError::Validation("Coordinator restart requested, but task resumption was not observed; inspect the new run and retained worktrees before retrying".into()));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests;
