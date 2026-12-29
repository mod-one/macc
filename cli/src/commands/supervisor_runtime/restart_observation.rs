//! Recovery means observed coordinator progress, not successful launcher creation.
use macc_core::coordinator::model::TaskRegistry;
use macc_core::coordinator_storage::{
    CoordinatorRun, CoordinatorStoragePaths, EventQuery, SqliteStorage,
};
use macc_core::service::coordinator_readiness::{performer_started, ready_child};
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

/// A slow restore can publish the new contract, advance the worker branch
/// and then finalize the checkpoint in separate observation windows. These
/// milestones only extend observation. They never establish worker startup.
pub(super) struct RecoveryProgress {
    seen: std::collections::BTreeSet<String>,
    remaining: u8,
}

impl RecoveryProgress {
    fn snapshot(
        paths: &ProjectPaths,
        ids: &[String],
    ) -> Option<std::collections::BTreeSet<String>> {
        let revision =
            macc_core::session_store::checkpoints::recovery::revision(&paths.root, ids).ok()?;
        // Exclude lease heartbeats and timestamps, which change even on a stalled run.
        let mut seen: std::collections::BTreeSet<_> = revision
            .as_array()?
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        let registry = macc_core::coordinator::decisions::registry(&paths.root).ok()?;
        for task in ids.iter().filter_map(|id| registry.find_task(id)) {
            if let Some(path) = task.worktree_path() {
                if let Ok(head) = macc_core::git::head_commit(std::path::Path::new(path)) {
                    seen.insert(format!("{}:{head}", task.id));
                }
            }
        }
        Some(seen)
    }
    pub(super) fn start(paths: &ProjectPaths, ids: &[String]) -> Option<Self> {
        Some(Self {
            seen: Self::snapshot(paths, ids)?,
            remaining: 3,
        })
    }
    fn advance(&mut self, current: std::collections::BTreeSet<String>) -> bool {
        if self.remaining == 0 || current.is_subset(&self.seen) {
            return false;
        }
        self.remaining -= 1;
        self.seen.extend(current);
        true
    }
}

pub async fn wait(
    paths: &ProjectPaths,
    policy: &super::StopPolicy,
    old_run: &str,
    launcher: i32,
    ids: &[String],
    timeout: Duration,
    mut progress: Option<RecoveryProgress>,
) -> Result<()> {
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(paths));
    let child = ready_child(paths, launcher).ok_or_else(|| {
        MaccError::Validation(format!(
            "Cannot verify coordinator restart for launcher {launcher}: missing child identity"
        ))
    })?;
    let mut deadline = Instant::now() + timeout;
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
            }
        } else {
            observed_since = None;
        }
        if Instant::now() >= deadline {
            if progress.as_mut().is_some_and(|p| {
                RecoveryProgress::snapshot(paths, ids).is_some_and(|current| p.advance(current))
            }) {
                deadline = Instant::now() + timeout;
                continue;
            }
            return Err(MaccError::Validation("Coordinator restart requested, but task resumption was not observed; inspect the new run and retained worktrees before retrying".into()));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests;
