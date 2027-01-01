//! Resource contention defers an action, never its peers. Reprobe on the
//! regular control-plane cycle without fabricating progress or a phase result.
use super::base::CoordinatorLog;
use crate::coordinator::{
    model::{Task, TaskRegistry},
    runtime::{CoordinatorJob, CoordinatorRunState},
    worker_activity,
};
use crate::{MaccError, Result};
use std::path::Path;

pub(super) fn available(
    root: &Path,
    registry: &TaskRegistry,
    task: &Task,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<bool> {
    match worker_activity::ensure_available(root, registry, task) {
        Ok(()) => Ok(true),
        Err(error) if defer(state, logger, &task.id, &error) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn defer(
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
    id: &str,
    error: &MaccError,
) -> bool {
    if !matches!(error, MaccError::Validation(message) if message.strip_prefix("Session store: ").unwrap_or(message).starts_with(crate::prd_queue::reporting::RESOURCE_WAIT))
        && !crate::session_store::checkpoints::capture_wait(error)
    {
        return false;
    }
    record(state, logger, id, error.to_string());
    true
}

pub(super) fn record(
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
    id: &str,
    reason: String,
) {
    let changed = state
        .resource_waits
        .get(id)
        .is_none_or(|(old, _)| old != &reason);
    if changed {
        if let Some(log) = logger {
            let _ = log.note(format!("- Deferred {id} until resource recheck: {reason}"));
        }
    }
    state.resource_waits.insert(id.to_owned(), (reason, true));
}

/// The original performer outcome is already durable. Recheck the assignment
/// before salvage or spawning another invocation, without reapplying the exit.
pub(crate) struct Retry {
    pub task: Task,
    pub job: CoordinatorJob,
}

pub(super) fn retry(
    repo_root: &Path,
    env_cfg: &crate::coordinator::types::CoordinatorEnvConfig,
    cfg: &crate::config::CoordinatorConfigResolved,
    state: &mut CoordinatorRunState,
    phase_timeout_seconds: usize,
    logger: Option<&dyn CoordinatorLog>,
    pending: Retry,
) -> Result<()> {
    use crate::coordinator::{
        engine as coordinator_engine,
        helpers::{
            append_coordinator_event_with_severity, now_iso_coordinator,
            recompute_resource_locks_from_tasks, set_registry_updated_at,
        },
        runtime as coordinator_runtime, EventKind,
    };
    use std::collections::BTreeMap;
    let mut registry =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())?;
    let typed = TaskRegistry::from_value(&registry)?;
    let Some(task) = typed.find_task(&pending.task.id) else {
        return Ok(());
    };
    if !task.same_phase_assignment(&pending.task)
        || task.task_runtime.run_id != pending.task.task_runtime.run_id
        || task.task_runtime.coordinator_epoch != pending.task.task_runtime.coordinator_epoch
        || task.task_runtime.heartbeat_source != pending.task.task_runtime.heartbeat_source
        || task.state != "claimed"
        || task.current_phase() != "dev"
        || task.runtime_pid().is_some()
        || task.manual_review_held()
        || task.task_runtime.extra.contains_key("decision_wait")
        || state.active_jobs.contains_key(&task.id)
    {
        return Ok(());
    }
    if !available(repo_root, &typed, task, state, logger)? {
        state.deferred_retries.push(pending);
        return Ok(());
    }
    let job = pending.job;
    let claim_id = task.task_runtime.claim_id.clone().unwrap_or_default();
    let epoch = task.task_runtime.coordinator_epoch.unwrap_or(0);
    let salvage_attempt_msg = format!(
        "pre-retry salvage check started task={} attempt={} status=retry",
        task.id, job.attempt
    );
    let _ = append_coordinator_event_with_severity(
        repo_root,
        EventKind::SalvageAttempt,
        &task.id,
        "dev",
        "started",
        &salvage_attempt_msg,
        "info",
    );
    let salvage_result = coordinator_engine::salvage_check_in_registry(
        &mut registry,
        &task.id,
        repo_root,
        env_cfg.merge_ai_fix.unwrap_or(cfg.merge_ai_fix),
        env_cfg
            .merge_hook_timeout_seconds
            .or(Some(cfg.merge_hook_timeout_seconds)),
        &now_iso_coordinator(),
        |event_type, task_id, phase, status, detail, severity| {
            let _ = append_coordinator_event_with_severity(
                repo_root, event_type, task_id, phase, status, detail, severity,
            );
        },
    )?;
    match salvage_result {
        coordinator_engine::SalvageResult::Merged => {
            let msg = format!(
                "pre-retry salvage merged committed work task={} base={}",
                task.id, job.base_branch
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::SalvageSuccess,
                &task.id,
                "dev",
                "done",
                &msg,
                "info",
            );
            recompute_resource_locks_from_tasks(&mut registry);
            set_registry_updated_at(&mut registry);
            crate::coordinator::state::coordinator_state_registry_save(
                repo_root,
                &BTreeMap::new(),
                &registry,
            )?;
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", msg));
            }
            return Ok(());
        }
        coordinator_engine::SalvageResult::ConflictProceedRetry => {
            let msg = format!(
                                "pre-retry salvage found commits but merge conflicted task={}; proceeding with retry",
                                task.id
                            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::SalvageConflict,
                &task.id,
                "dev",
                "warning",
                &msg,
                "warning",
            );
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", msg));
            }
        }
        coordinator_engine::SalvageResult::NoCommitsProceedRetry => {
            let msg = format!(
                "pre-retry salvage found no task commits task={}; proceeding with retry",
                task.id
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::SalvageNoCommits,
                &task.id,
                "dev",
                "done",
                &msg,
                "info",
            );
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", msg));
            }
        }
    }
    let task_id = task.id.clone();
    let current_exe = std::env::current_exe().map_err(|e| {
        MaccError::Validation(format!("Failed to resolve current executable path: {}", e))
    })?;
    let group = coordinator_runtime::spawn_performer_job(
        &current_exe,
        repo_root,
        &task_id,
        &job.base_branch,
        &job.worktree_path,
        &state.event_tx,
        &mut state.join_set,
        phase_timeout_seconds,
        state.performer_ipc_addr.as_deref(),
        &claim_id,
        epoch,
        &[], // retry preserves previous performer env
        state.activity_wake.clone(),
    )?;
    crate::coordinator::state::record_retry_group(
        repo_root,
        &BTreeMap::new(),
        &task_id,
        &claim_id,
        epoch,
        group.as_ref(),
    )?;
    state.active_jobs.insert(
        task_id,
        CoordinatorJob {
            tool: job.tool,
            base_branch: job.base_branch,
            worktree_path: job.worktree_path,
            attempt: job.attempt + 1,
            started_at: std::time::Instant::now(),
            group,
            failure_signaled_at: None,
        },
    );
    if let Some(log) = logger {
        let _ = log.note(format!(
            "- Task {} retry scheduled attempt={}",
            task.id,
            job.attempt + 1
        ));
    }

    Ok(())
}
