//! Ordinary launches and supervised restarts share a spawn-relative recovery budget.
use super::{ready_child, startup_error, startup_exit, RecoveryProgress};
use crate::{
    coordinator::managed_command_registry::{get_managed_command, ManagedCommandRecord},
    coordinator_storage::{CoordinatorStoragePaths, SqliteStorage},
    process_ownership::launched_group::Scope,
    service::coordinator::ManagedLaunch,
    MaccError, ProjectPaths, Result,
};
use std::time::{Duration, Instant};

/// Compatibility for a client attaching to a launcher it did not spawn.
pub(crate) fn registered_launch(
    paths: &ProjectPaths,
    record: ManagedCommandRecord,
) -> Result<ManagedLaunch> {
    let invalid =
        || MaccError::Validation("Coordinator launch identity is unavailable or changed".into());
    let pid = record.pid;
    let started =
        chrono::DateTime::parse_from_rfc3339(&record.started_at).map_err(|_| invalid())?;
    let elapsed = chrono::Utc::now()
        .signed_duration_since(started)
        .to_std()
        .unwrap_or_default();
    Ok(ManagedLaunch {
        group: record
            .group
            .filter(|g| g.leader == pid && g.scope == Scope::CoordinatorSession)
            .ok_or_else(invalid)?,
        started: Instant::now().checked_sub(elapsed).ok_or_else(invalid)?,
        preparation_timeout: crate::service::preparation::startup_timeout(&paths.root)?,
    })
}

pub fn wait_managed(paths: &ProjectPaths, launch: &ManagedLaunch, timeout: Duration) -> Result<()> {
    let window = timeout.max(Duration::from_secs(30));
    wait_with_window(paths, launch, window)
}

fn wait_with_window(paths: &ProjectPaths, launch: &ManagedLaunch, window: Duration) -> Result<()> {
    let pid = launch.group.leader;
    let storage = SqliteStorage::read_only(CoordinatorStoragePaths::from_project_paths(paths));
    let mut budget = RecoveryProgress::new(window, launch.preparation_timeout);
    let mut timeout = None;
    loop {
        // The wrapper clears stale PID-keyed results before publishing its generation.
        if generation_matches(paths, launch) {
            if startup_exit(paths, pid)? {
                return Ok(());
            }
            // A new project's SQLite file may not exist during preparation.
            if storage.paths.sqlite_path.is_file()
                && crate::coordinator::tick_progress::read(&paths.root)?.is_some()
            {
                if let Some(run) = storage.get_latest_coordinator_run()? {
                    if matches!(run.status.as_str(), "running" | "draining")
                        && budget.sample(paths, launch, &run, None)?
                        && ready_child(paths, pid) == Some(run.pid)
                    {
                        return Ok(());
                    }
                }
            }
        }
        let elapsed = launch.started.elapsed();
        if elapsed >= budget.deadline() {
            if let Some(error) = timeout {
                return Err(error);
            }
            // Read diagnostics first. Then give the last publication a fresh
            // identity/epoch check immediately before the caller rolls back.
            timeout = Some(startup_error(
                paths,
                pid,
                &format!(
                    "Coordinator readiness timed out after {} seconds",
                    elapsed.as_secs()
                ),
            ));
            continue;
        }
        timeout = None;
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn result_path(paths: &ProjectPaths, pid: i32, suffix: &str) -> std::path::PathBuf {
    paths
        .macc_dir
        .join(format!("state/managed-command-results/run-{pid}.{suffix}"))
}

pub(super) fn generation_matches(paths: &ProjectPaths, launch: &ManagedLaunch) -> bool {
    let group = &launch.group;
    group.scope == Scope::CoordinatorSession
        && group.leader > 1
        && !group.generation.is_nil()
        && std::fs::read_to_string(result_path(paths, group.leader, "generation"))
            .is_ok_and(|s| s.trim() == group.generation.to_string())
}

/// Never redirect startup rollback to the project's latest command.
pub fn rollback(paths: &ProjectPaths, launch: &ManagedLaunch) -> Result<String> {
    let group = &launch.group;
    if !get_managed_command(paths, "run")?
        .is_some_and(|r| r.pid == group.leader && r.group.as_ref() == Some(group))
        || !generation_matches(paths, launch)
        || !group.is_running()?
    {
        return Ok("original launch exited or changed, no signal sent".into());
    }
    #[cfg(target_os = "linux")]
    if !group.matches_launch(&[])? {
        return Ok("launcher generation changed, no signal sent".into());
    }
    let count = group.stop(true, Duration::from_millis(800))?;
    Ok(if count == 0 {
        "no matching process"
    } else {
        "stopped"
    }
    .into())
}
