//! Runtime readiness is independent of recovery. Serialize workspace operations,
//! but keep observing the coordinator and accepting shutdown during Git I/O.
use super::{watchdog, workspace, write_json, StopPolicy};
use macc_core::{
    coordinator::{helpers::is_pid_running, state_runtime::reconcile_stopped_workers},
    coordinator_storage::{CoordinatorStoragePaths, SqliteStorage},
    MaccError, ProjectPaths, Result,
};
use serde_json::json;
use std::{path::Path, time::Duration};

pub(super) fn publish(root: &Path, stage: &str, detail: &str) -> Result<()> {
    tracing::info!(stage, detail, "Supervisor startup");
    health(root, stage, detail)
}

fn health(root: &Path, stage: &str, detail: &str) -> Result<()> {
    write_json(
        &root.join(".macc/state/supervisor-health.json"),
        &json!({
            "checked_at": chrono::Utc::now().to_rfc3339(),
            "health": {"status":"starting"}, "startup_stage":stage, "detail":detail,
        }),
    )
}

pub(super) type Progress = tokio::sync::mpsc::UnboundedSender<(&'static str, String)>;

pub(super) async fn recover(
    paths: &ProjectPaths,
    policy: &StopPolicy,
    previous: &mut Option<watchdog::ConfirmationKey>,
) -> Result<()> {
    let canonical = macc_core::load_canonical_config(&paths.config_path)?;
    let config = canonical.automation.supervisor.unwrap_or_default();
    let grace = macc_core::config::CoordinatorConfigResolved::resolve(
        canonical.automation.coordinator.as_ref(),
    )
    .ghost_heartbeat_grace_seconds;
    let check_workers = !policy.requested(paths)?;
    let project = paths.clone();
    watch(paths, &config, previous, true, move |progress| {
        if check_workers {
            let count = reconcile_stopped_workers(&project, grace)?;
            if count > 0 {
                tracing::info!(
                    count,
                    "Reconciled inactive workers before supervisor recovery"
                );
            }
        }
        workspace::reconcile_with_progress(&project.root, Some(progress))
    })
    .await
}

pub(super) async fn watch<T: Send + 'static>(
    paths: &ProjectPaths,
    config: &macc_core::supervisor::SupervisorConfig,
    previous: &mut Option<watchdog::ConfirmationKey>,
    startup: bool,
    operation: impl FnOnce(&Progress) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (progress, mut updates) = tokio::sync::mpsc::unbounded_channel();
    let mut current = ("workers", String::from("Checking stopped worker processes"));
    if startup {
        publish(&paths.root, current.0, &current.1)?;
    }
    let mut job = tokio::task::spawn_blocking(move || operation(&progress));
    let interval = Duration::from_secs(config.watchdog_interval_seconds.max(1));
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            Some(step) = updates.recv() => {
                current = step;
                tracing::info!(stage=current.0, detail=%current.1, "Supervisor workspace");
                if startup {
                    if let Err(error) = health(&paths.root, current.0, &current.1) {
                        tracing::warn!(%error, "Cannot publish startup stage");
                    }
                }
            }
            result = &mut job => return result.map_err(|e| MaccError::Validation(format!("Supervisor workspace operation failed: {e}")))?,
            _ = ticks.tick() => {
                // A failed observation must not detach the writer or let a
                // subsequent monitor start a second checkout against the slot.
                if let Err(error) = observe(paths, config.log_analysis_window_seconds, previous) {
                    tracing::warn!(%error, "Watchdog observation deferred during workspace operation");
                }
                if startup {
                    if let Err(error) = health(&paths.root, current.0, &current.1) {
                        tracing::warn!(%error, "Cannot publish startup heartbeat");
                    }
                }
            }
        }
    }
}

fn observe(
    paths: &ProjectPaths,
    window: u64,
    previous: &mut Option<watchdog::ConfirmationKey>,
) -> Result<()> {
    let storage = CoordinatorStoragePaths::from_project_paths(paths);
    if storage.sqlite_path.exists() {
        let run = SqliteStorage::read_only(storage).get_latest_coordinator_run()?;
        watchdog::inspect(
            paths,
            run.as_ref().filter(|r| is_pid_running(r.pid)),
            window,
            previous,
        )?;
    }
    Ok(())
}
