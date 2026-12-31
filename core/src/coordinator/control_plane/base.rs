use super::phase_handoff::handle_phase_tool_unavailability;
use crate::config::CoordinatorConfigResolved;
use crate::coordinator::helpers::{
    append_coordinator_event, append_coordinator_event_with_severity, append_phase_skipped_event,
    now_iso_coordinator, recompute_resource_locks_from_tasks, set_registry_updated_at,
};
use crate::coordinator::ipc::ensure_performer_ipc_listener;
use crate::coordinator::model::{PrdInput, Task, TaskRegistry};
use crate::coordinator::rate_limit::E602_QUOTA_EXHAUSTED;
use crate::coordinator::runtime::{
    CoordinatorJob, CoordinatorMergeJob, CoordinatorRunState, CoordinatorRuntimeEventKind,
};
use crate::coordinator::types::CoordinatorEnvConfig;
use crate::coordinator::EventKind;
use crate::coordinator::{engine as coordinator_engine, runtime as coordinator_runtime};
use crate::{MaccError, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use super::dispatch::{dispatch_limit_reached, run_dispatch_pipeline, DispatchPipelineContext};
use super::phase_runner::{
    append_task_lifecycle_event_with_session, refresh_task_active_session_id_in_registry,
    task_active_session_id_from_registry,
};
#[cfg(test)]
use super::sanitize::{prepare_clean_worktree, SanitizeOptions};
#[cfg(test)]
use super::{
    dispatch::select_dispatch_candidate,
    merge_gate::{merge_gate_check, MergeGateResult},
    sanitize::maybe_rollback_new_worktree_on_sanitize_failure,
};

pub trait CoordinatorLog: Sync {
    fn note(&self, line: String) -> Result<()>;
}

fn aggregate_performer_logs_after_completion(
    repo_root: &Path,
    task_id: &str,
    logger: Option<&dyn CoordinatorLog>,
) {
    match crate::coordinator::logs::aggregate_performer_logs(repo_root) {
        Ok(copied) => {
            if copied > 0 {
                let msg = format!(
                    "performer log aggregation updated task={} copied={}",
                    task_id, copied
                );
                let _ = append_coordinator_event_with_severity(
                    repo_root,
                    EventKind::PerformerLogsAggregated,
                    task_id,
                    "dev",
                    "success",
                    &msg,
                    "info",
                );
                if let Some(log) = logger {
                    let _ = log.note(format!("- {}", msg));
                }
            }
        }
        Err(err) => {
            let msg = format!(
                "performer log aggregation failed task={} error={}",
                task_id, err
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::PerformerLogsAggregationFailed,
                task_id,
                "dev",
                "failed",
                &msg,
                "warning",
            );
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", msg));
            }
        }
    }
}

#[cfg(test)]
fn record_dispatch_retry_or_block(
    repo_root: &Path,
    state: &mut CoordinatorRunState,
    task_id: &str,
    cooldown_seconds: u64,
    max_dispatch_retries: u32,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<bool> {
    let retry_count = {
        let entry = state
            .dispatch_retry_count
            .entry(task_id.to_string())
            .or_insert(0);
        *entry += 1;
        *entry
    };
    if retry_count >= max_dispatch_retries {
        let registry_value = crate::coordinator::state::coordinator_state_registry_load(
            repo_root,
            &BTreeMap::new(),
        )?;
        let mut registry = TaskRegistry::from_value(&registry_value)?;
        let mut blocked = false;
        if let Some(task) = registry.find_task_mut(task_id) {
            task.state = "blocked".to_string();
            let runtime = task.ensure_runtime();
            runtime.status = Some("failed".to_string());
            runtime.last_error = Some("dispatch_retry_limit_exceeded".to_string());
            runtime.set_last_error_details(
                "E901",
                "coordinator",
                "dispatch_retry_limit_exceeded".to_string(),
            );
            let now = now_iso_coordinator();
            task.updated_at = Some(now.clone());
            task.state_changed_at = Some(now.clone());
            registry.recompute_resource_locks(&now);
            registry.set_updated_at(now);
            crate::coordinator::state::coordinator_state_registry_save(
                repo_root,
                &BTreeMap::new(),
                &registry.to_value()?,
            )?;
            blocked = true;
        }
        state.dispatch_retry_count.remove(task_id);
        state.dispatch_retry_not_before.remove(task_id);
        let msg = format!(
            "dispatch retry limit reached task={} retry_count={} max_dispatch_retries={}",
            task_id, retry_count, max_dispatch_retries
        );
        let _ = append_coordinator_event_with_severity(
            repo_root,
            EventKind::DispatchRetryLimitReached,
            task_id,
            "dev",
            "failed",
            &msg,
            "warning",
        );
        if let Some(log) = logger {
            let _ = log.note(format!("- {}", msg));
        }
        return Ok(blocked);
    }

    if cooldown_seconds > 0 {
        state.dispatch_retry_not_before.insert(
            task_id.to_string(),
            Instant::now() + Duration::from_secs(cooldown_seconds),
        );
    }
    Ok(false)
}

fn resolve_merge_timeout_seconds(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> usize {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .merge_job_timeout_seconds
        .unwrap_or(cfg.merge_job_timeout_seconds)
}

pub(super) fn retry_count_for_task(registry: &serde_json::Value, task_id: &str) -> usize {
    crate::coordinator::model::TaskRegistry::from_value(registry)
        .ok()
        .and_then(|typed| {
            typed
                .find_task(task_id)
                .map(|task| task.task_runtime.retries_count())
        })
        .unwrap_or(0)
}

pub(super) fn mark_task_merged_from_merge_gate(
    registry: &mut serde_json::Value,
    task_id: &str,
    now: &str,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    task.set_workflow_state(crate::coordinator::WorkflowState::Merged);
    task.clear_assignment();
    let runtime = task.ensure_runtime();
    runtime.status = Some("idle".to_string());
    runtime.pid = None;
    runtime.clear_attempt_start();
    runtime.current_phase = None;
    runtime.merge_result_pending = Some(false);
    task.touch_state_changed(now);
    typed.recompute_resource_locks(now);
    typed.set_updated_at(now.to_string());
    *registry = typed.to_value()?;
    Ok(())
}

/// Persist the volatile throttle registry to SQLite so cooldowns survive restart.
pub(super) fn persist_throttle_registry(
    repo_root: &Path,
    registry: &crate::coordinator::rate_limit::ToolThrottleRegistry,
    tool_id: &str,
) -> Result<()> {
    let paths = crate::ProjectPaths::from_root(repo_root);
    let storage_paths =
        crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&paths);
    let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
    // Do not overwrite concurrent operator changes to other tools.
    if let Some(state) = registry.get(tool_id) {
        sqlite.upsert_tool_throttle(tool_id, state)
    } else {
        sqlite.delete_tool_throttle(tool_id).map(|_| ())
    }
}

/// Detect transient tool unavailability in a phase failure reason string.
///
/// The phase executor returns a free-form error string. We look for known
/// markers that indicate the tool is temporarily unavailable:
/// - E602 quota exhaustion (hard quota limit)
/// - E601 rate-limit / overloaded
/// - E603 session conflict
/// - E101 timeout / network errors
/// - Provider-specific patterns (TerminalQuotaError, 429, 529, etc.)
fn is_tool_unavailability_error(reason: &str) -> bool {
    // Canonical error codes
    if reason.contains(E602_QUOTA_EXHAUSTED) {
        return true;
    }
    for code in &["E601", "E603", "E101"] {
        if reason.contains(code) {
            return true;
        }
    }
    let lower = reason.to_ascii_lowercase();
    // Quota exhaustion patterns
    if lower.contains("terminalquotaerror") {
        return true;
    }
    if lower.contains("quota") && (lower.contains("exhaust") || lower.contains("exceeded")) {
        return true;
    }
    if lower.contains("exhausted your capacity") {
        return true;
    }
    // Session daily-limit message: "You're out of extra usage · resets <time>"
    if lower.contains("out of extra usage") {
        return true;
    }
    // Provider plan usage limit, e.g. "You’ve hit your usage limit … try again
    // at <date>". The adapter normalizer already maps it to E602; without this
    // gate the phase failure blocked the task (E901) instead of throttling.
    if lower.contains("your usage limit")
        || lower.contains("usage limit reached")
        || lower.contains("usage limit exceeded")
    {
        return true;
    }
    // Rate-limit / overloaded patterns
    if lower.contains("rate limit") || lower.contains("rate_limit") || lower.contains("ratelimit") {
        return true;
    }
    if lower.contains("too many requests") || lower.contains("429") {
        return true;
    }
    if lower.contains("overloaded") || lower.contains("529") {
        return true;
    }
    // Session conflict patterns
    if lower.contains("session conflict") || lower.contains("already in use") {
        return true;
    }
    // Timeout / network patterns
    if lower.contains("timed out") || lower.contains("timeout") {
        return true;
    }
    if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("network error")
    {
        return true;
    }
    false
}

/// Default cooldown (seconds) per error code when the provider doesn't specify
/// a `retry_after_seconds` value.
fn default_cooldown_for_code(error_code: &str) -> u64 {
    match error_code {
        "E602" => 3600, // Quota exhaustion: 1 hour
        "E601" => 120,  // Rate-limit / overloaded: 2 minutes
        "E603" => 60,   // Session conflict: 1 minute
        "E101" => 30,   // Timeout / network: 30 seconds
        _ => 120,       // Unknown transient: 2 minutes
    }
}

/// Transient error codes that should trigger the tool-unavailability handler.
const TRANSIENT_ERROR_CODES: &[&str] = &["E601", "E602", "E603", "E101"];

/// Try to classify a phase failure reason via the per-adapter error normalizers.
/// Returns `(error_code, cooldown_seconds)` if the error is a transient
/// tool-unavailability error (E601, E602, E603, E101).
pub(super) fn extract_cooldown_from_reason(
    reason: &str,
    tool_id: &str,
    normalizer_registry: &crate::coordinator::error_normalizer::NormalizerRegistry,
) -> Option<(String, u64)> {
    let normalizer = normalizer_registry.get(tool_id)?;
    let te = normalizer.normalize(1, reason, reason)?;
    if TRANSIENT_ERROR_CODES.contains(&te.error_code.as_str()) {
        let cooldown = te
            .retry_after_seconds
            .unwrap_or_else(|| default_cooldown_for_code(&te.error_code));
        Some((te.error_code, cooldown))
    } else {
        None
    }
}

#[cfg(test)]
fn should_emit_priority_zero_dispatch_skip(state: &mut CoordinatorRunState, task_id: &str) -> bool {
    if state.last_priority_zero_dispatch_block_task_id.as_deref() == Some(task_id) {
        return false;
    }
    state.last_priority_zero_dispatch_block_task_id = Some(task_id.to_string());
    true
}

async fn switch_worktree_to_base_after_merge(
    repo_root: &Path,
    task: &Task,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    let task_id = task.id.as_str();
    let worktree_path = task.worktree_path().unwrap_or_default();
    if task_id.is_empty() || worktree_path.is_empty() {
        return Ok(());
    }
    let base_branch = task.base_branch("master");

    let wt = Path::new(worktree_path);
    let _roles = crate::coordinator::worktree_roles::lock(repo_root)?;
    let metadata = crate::coordinator::worktree_roles::performer_metadata(repo_root, wt);
    let current_branch = crate::git::current_branch_name(wt)?;
    let result = if metadata
        .as_ref()
        .is_none_or(|metadata| metadata.branch != current_branch)
        || Some(current_branch.as_str()) != task.branch()
    {
        Err("ownership changed")
    } else if !coordinator_engine::is_worktree_healthy(wt)
        || !crate::git::status_porcelain_v1(wt, true)?.is_empty()
    {
        Err("local changes or Git operation in progress")
    } else if !crate::git::merge_base_is_ancestor(wt, "HEAD", &base_branch)? {
        Err("worker HEAD has unmerged commits")
    } else if crate::git::checkout_detach_async(wt).await? {
        if let Some(mut metadata) = metadata {
            metadata.released_head = Some(crate::git::head_commit(wt)?);
            crate::worktree::write_worktree_metadata(wt, metadata)?;
        }
        Ok(())
    } else {
        Err("Git refused to detach the merged branch")
    };
    // Detaching at the integrated commit requires no file changes. The next
    // assignment checks out its own base with ignored-file protection.
    let (status, severity, msg) = match result {
        Ok(()) => (
            "success",
            "info",
            format!("Released merged worktree {} for {task_id}", wt.display()),
        ),
        Err(reason) => (
            "retained",
            "warning",
            format!("Retained worktree {} for {task_id}: {reason}", wt.display()),
        ),
    };
    let _ = append_coordinator_event_with_severity(
        repo_root,
        EventKind::WorktreeSwitch,
        task_id,
        "merge",
        status,
        &msg,
        severity,
    );
    if let Some(log) = logger {
        let _ = log.note(format!("- {}", msg));
    }
    Ok(())
}

pub fn sync_registry_from_prd_native(
    repo_root: &Path,
    prd_file: &Path,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    if let Err(error) = crate::coordinator::resume_check::consume_replay(repo_root, prd_file) {
        tracing::warn!(%error,"Deferred operator response replay");
    }
    let reader = crate::coordinator_storage::CoordinatorReader::for_project(
        &crate::ProjectPaths::from_root(repo_root),
    )?;
    let mut registry = reader.saved_registry()?;
    // Runs every cycle: only a registry that really changed is saved.
    let stored = registry.clone();
    let raw_prd = std::fs::read_to_string(prd_file).map_err(|e| MaccError::Io {
        path: prd_file.to_string_lossy().into(),
        action: "read coordinator prd".into(),
        source: e,
    })?;
    let prd: PrdInput = serde_json::from_str(&raw_prd).map_err(|e| {
        MaccError::Validation(format!("Failed to parse PRD {}: {}", prd_file.display(), e))
    })?;
    let mut by_id: HashMap<_, _> = stored.tasks.iter().map(|t| (t.id.as_str(), t)).collect();

    let mut merged = Vec::with_capacity(prd.tasks.len());
    for prd_task in prd.tasks {
        if prd_task.id.is_empty() {
            continue;
        }
        let before = by_id.remove(prd_task.id.as_str());
        if let Some(held) = before.filter(|task| task.manual_review_held()) {
            // Synchronize the latest contract only after the retained work is released.
            merged.push(held.clone());
            continue;
        }
        let mut task = prd_task.project(before);
        if let Some(gate) = task.gate.as_ref() {
            let problems = gate.validate_human_approval(&task.id, &task.dependencies);
            if !problems.is_empty() {
                // An invalid gate must never degrade into an ordinary task that
                // a performer would try to "approve": park it as blocked.
                task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
                task.ensure_runtime().set_last_error_details(
                    "E908",
                    "prd",
                    format!("Invalid human approval gate: {}", problems.join("; ")),
                );
            } else if gate.is_human_approval()
                && task.task_runtime.last_error_code.as_deref() == Some("E908")
            {
                task.set_workflow_state(crate::coordinator::WorkflowState::Todo);
                let runtime = task.ensure_runtime();
                runtime.last_error = None;
                runtime.last_error_code = None;
                runtime.last_error_origin = None;
                runtime.last_error_message = None;
            }
        }
        let runtime = task.ensure_runtime();
        runtime.status.get_or_insert_with(|| "idle".into());
        runtime.merge_result_pending.get_or_insert(false);
        if before != Some(&task) {
            task.updated_at = Some(now_iso_coordinator());
        }
        merged.push(task);
    }

    // A PRD edit must not silently orphan a worker under inspection.
    merged.extend(
        stored
            .tasks
            .iter()
            .filter(|t| t.manual_review_held() && by_id.contains_key(t.id.as_str()))
            .cloned(),
    );
    let tasks_changed = registry.tasks != merged;
    registry.tasks = merged;
    crate::prd_queue::sync_dependencies(repo_root, prd_file, &mut registry)?;
    // Human approval gates first: an approval recorded since the last cycle
    // must satisfy dependants before block propagation runs, and a gate must
    // be parked in `waiting_approval` before the dispatcher can see it.
    let gate_result = crate::coordinator::approval::reconcile_human_gates_for_project(
        repo_root,
        &mut registry,
        &now_iso_coordinator(),
    );
    let gate_transitions = if crate::coordinator::decisions::policy(repo_root)?.enabled {
        gate_result?
    } else {
        gate_result.unwrap_or_else(|err| {
            if let Some(log) = logger {
                let _ = log.note(format!("- Human gate reconciliation skipped: {err}"));
            }
            Vec::new()
        })
    };
    if let Some(log) = logger {
        for t in &gate_transitions {
            let _ = log.note(format!(
                "- Approval gate {} {}: {}",
                t.task_id, t.event, t.detail
            ));
        }
    }
    let reconciled_blocks =
        crate::coordinator::decisions::sync_with_blocks(repo_root, prd_file, &mut registry)?;
    registry.recompute_resource_locks(&now_iso_coordinator());
    let task_count = registry.tasks.len();
    let changed = registry != stored;
    if changed {
        registry.set_updated_at(now_iso_coordinator());
        crate::coordinator::state::save_registry(&reader, registry)?;
        crate::coordinator::tick_progress::recovery::registry_published(repo_root);
    }

    if let Some(log) = logger {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_LOG_TS: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last = LAST_LOG_TS.load(Ordering::Relaxed);

        if tasks_changed || now.saturating_sub(last) >= 300 {
            let _ = log.note(format!("Registry synced from PRD (tasks={task_count})"));
            LAST_LOG_TS.store(now, Ordering::Relaxed);
        }
        if !reconciled_blocks.is_empty() {
            let _ = log.note(format!(
                "Reconciled declared/dependency blocks: {}",
                reconciled_blocks.join(", ")
            ));
        }
    }
    Ok(())
}

fn check_and_emit_skipped_phases(
    repo_root: &Path,
    task: &mut Task,
    phases: &crate::config::PhasesConfig,
) -> Result<bool> {
    let mut changed = false;
    let task_id = task.id.clone();
    let runtime = task.ensure_runtime();

    if !phases.testing.enabled && !runtime.test_requested() {
        let already_emitted = runtime
            .extra
            .get("test_skipped_emitted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !already_emitted {
            let _ = append_phase_skipped_event(
                repo_root,
                &task_id,
                "test",
                "disabled_by_config",
                "testing skipped by config",
            );
            runtime.extra.insert(
                "test_skipped_emitted".to_string(),
                serde_json::Value::Bool(true),
            );
            changed = true;
        }
    }

    if !phases.review.enabled
        && !runtime.review_needs_verdict()
        && !runtime.extra.contains_key("review_refresh_required")
    {
        let already_emitted = runtime
            .extra
            .get("review_skipped_emitted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !already_emitted {
            let _ = append_phase_skipped_event(
                repo_root,
                &task_id,
                "review",
                "disabled_by_config",
                "review skipped by config",
            );
            runtime.extra.insert(
                "review_skipped_emitted".to_string(),
                serde_json::Value::Bool(true),
            );
            changed = true;
        }
    }

    Ok(changed)
}

pub async fn advance_tasks_native(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    coordinator_tool_override: Option<&str>,
    phase_runner_max_attempts: usize,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<coordinator_engine::AdvanceResult> {
    // A manual retry and a second driver share the same task budgets. Acquire
    // ownership before reading the registry and keep it through result collection.
    let guard = match state
        .phase_job
        .as_mut()
        .and_then(|job| job.driver_guard.take())
    {
        Some(guard) => guard,
        None => match super::try_phase_driver(repo_root)? {
            Some(guard) => guard,
            None => {
                return Ok(coordinator_engine::AdvanceResult {
                    progressed: true,
                    blocked_merge: None,
                })
            }
        },
    };
    let result = advance_owned(
        repo_root,
        env_cfg,
        coordinator,
        coordinator_tool_override,
        phase_runner_max_attempts,
        state,
        logger,
    )
    .await;
    if let Some(job) = &mut state.phase_job {
        job.driver_guard = Some(guard);
    }
    result
}

async fn advance_owned(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    coordinator_tool_override: Option<&str>,
    phase_runner_max_attempts: usize,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<coordinator_engine::AdvanceResult> {
    let mut cfg = CoordinatorConfigResolved::resolve(coordinator);
    if let Some(disable) = env_cfg.disable_testing {
        if disable {
            cfg.phases.testing.enabled = false;
            cfg.phases.testing.mode = "disabled".to_string();
        }
    }
    if let Some(disable) = env_cfg.disable_review {
        if disable {
            cfg.phases.review.enabled = false;
            cfg.phases.review.mode = "disabled".to_string();
        }
    }
    if let Some(ref mode) = env_cfg.testing_mode {
        cfg.phases.testing.mode = mode.clone();
        cfg.phases.testing.enabled = mode != "disabled";
    }
    if let Some(ref mode) = env_cfg.review_mode {
        cfg.phases.review.mode = mode.clone();
        cfg.phases.review.enabled = mode != "disabled";
    }
    let mut registry =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())?;

    if let Some(job) = state.phase_job.as_ref() {
        let current = TaskRegistry::from_value(&registry)?;
        if !current
            .find_task(&job.task.id)
            .is_some_and(|task| job.matches_task(task))
        {
            let mut job = state.phase_job.take().expect("active phase exists");
            let waiting = if let Some(task) = current
                .find_task(&job.task.id)
                .filter(|t| job.task.same_phase_assignment(t) && t.state == "blocked")
            {
                crate::coordinator::decisions::pending_for_task(repo_root, &task.id)?.filter(|p| {
                    task.task_runtime
                        .extra
                        .get("decision_wait")
                        .and_then(serde_json::Value::as_str)
                        == Some(p.id.as_str())
                })
            } else {
                None
            };
            job.cancel_and_wait().await;
            job.drain_logs(logger);
            registry = crate::coordinator::state::coordinator_state_registry_load(
                repo_root,
                &BTreeMap::new(),
            )?;
            let mut suspended = false;
            if let Some(pending) = waiting {
                let mut retained = TaskRegistry::from_value(&registry)?;
                if let Some(task) = retained.find_task_mut(&job.task.id).filter(|t| {
                    job.task.same_phase_assignment(t)
                        && t.state == "blocked"
                        && t.task_runtime
                            .extra
                            .get("decision_wait")
                            .and_then(serde_json::Value::as_str)
                            == Some(pending.id.as_str())
                }) {
                    job.settle_cancelled(task);
                    super::phase_job::suspend(task, job.mode, &pending);
                    crate::coordinator::state::coordinator_state_registry_save(
                        repo_root,
                        &BTreeMap::new(),
                        &retained.to_value()?,
                    )?;
                    append_coordinator_event(
                        repo_root,
                        EventKind::PhaseSuspended,
                        &job.task.id,
                        job.mode,
                        "waiting_decision",
                        &pending.reason(),
                    )?;
                    registry = retained.to_value()?;
                    suspended = true;
                }
            }
            if !suspended {
                let mut retained = TaskRegistry::from_value(&registry)?;
                if retained
                    .find_task_mut(&job.task.id)
                    .is_some_and(|t| job.settle_cancelled(t))
                {
                    registry = retained.to_value()?;
                    crate::coordinator::state::coordinator_state_registry_save(
                        repo_root,
                        &BTreeMap::new(),
                        &registry,
                    )?;
                }
                append_coordinator_event(
                    repo_root,
                    EventKind::PhaseResultStale,
                    &job.task.id,
                    job.mode,
                    "discarded",
                    "Task state, branch or worktree changed during phase; worker cancelled",
                )?;
            }
        }
    }

    // --- Emit skipped phase events if phases are disabled ---
    let max_review_cycles = env_cfg.max_review_cycles.or(cfg.max_review_cycles);
    let mut registry_typed = TaskRegistry::from_value(&registry)?;
    let now = now_iso_coordinator();
    let mut recovered_roots = Vec::new();
    let mut skipped_phases_changed = false;
    for task in &mut registry_typed.tasks {
        if task.manual_review_held() {
            continue;
        }
        use crate::coordinator::WorkflowState;
        if !state
            .phase_job
            .as_ref()
            .is_some_and(|job| job.task.id == task.id)
            && super::phase_recovery::reconcile(repo_root, task, max_review_cycles, &now)
        {
            recovered_roots.push(task.id.clone());
            skipped_phases_changed = true;
        }
        if let Some(mode) = task.unverified_web_phase() {
            coordinator_engine::block_unapplicable_phase_outcome(
                task, mode, "idle phase has no execution result. Inspect the retained assignment before recovery", &now,
            );
            skipped_phases_changed = true;
            continue;
        }
        if crate::coordinator::review_budget::reconsider(task, max_review_cycles, &now) {
            recovered_roots.push(task.id.clone());
            skipped_phases_changed = true;
        }
        let ws = task.workflow_state().unwrap_or(WorkflowState::Todo);
        if ws != WorkflowState::Todo
            && ws != WorkflowState::Claimed
            && check_and_emit_skipped_phases(repo_root, task, &cfg.phases)?
        {
            skipped_phases_changed = true;
        }
    }
    if skipped_phases_changed {
        for root in recovered_roots {
            crate::coordinator::task_selector::reconcile_after_edit(
                &mut registry_typed,
                &root,
                &now,
            );
        }
        registry = registry_typed.to_value()?;
    }

    let registry_snapshot = TaskRegistry::from_value(&registry)?;
    let mut progressed = skipped_phases_changed;
    let blocked_merge: Option<(String, String)> = None;
    let merge_timeout = resolve_merge_timeout_seconds(env_cfg, coordinator);
    // Derive enabled tools for fallback routing in E602 handling.
    let enabled_tools: Vec<String> = coordinator
        .map(|c| c.tool_priority.clone())
        .unwrap_or_default();
    let active_merge_ids = state
        .active_merge_jobs
        .keys()
        .cloned()
        .collect::<HashSet<_>>();
    let mut actions = coordinator_engine::build_advance_actions(
        &registry,
        &active_merge_ids,
        &now,
        max_review_cycles,
        &cfg.phases,
        crate::coordinator::decisions::policy(repo_root)?.enabled,
    )?;
    if let Some(job) = state.phase_job.as_mut() {
        job.drain_logs(logger);
        actions.retain(|action| match action {
            coordinator_engine::AdvanceTaskAction::RunPhase { task_id, .. }
            | coordinator_engine::AdvanceTaskAction::QueueMerge { task_id, .. }
            | coordinator_engine::AdvanceTaskAction::BlockReviewBudget { task_id }
            | coordinator_engine::AdvanceTaskAction::BlockNoBranch { task_id } => {
                task_id != &job.task.id
            }
        });
        if job.is_finished() {
            actions.insert(
                0,
                coordinator_engine::AdvanceTaskAction::RunPhase {
                    task_id: job.task.id.clone(),
                    mode: job.mode,
                    transition: job.transition,
                },
            );
        }
    }
    if !actions.is_empty() {
        if let Some(log) = logger {
            let _ = log.note(format!("- Advance started (actions={})", actions.len()));
        }
    }
    let mut pending_phase = None;
    // Keep ownership through the final registry write, even after the job
    // itself leaves scope. A sync must never see a result half-collected.
    let mut collected_owner = None;
    for action in actions {
        match action {
            coordinator_engine::AdvanceTaskAction::RunPhase {
                task_id,
                mode,
                transition,
            } => {
                let task_snapshot =
                    registry_snapshot
                        .find_task(&task_id)
                        .cloned()
                        .ok_or_else(|| {
                            MaccError::Validation(format!(
                                "Task '{}' not found while advancing phase",
                                task_id
                            ))
                        })?;

                if state.phase_job.is_none() {
                    // Launch only after the registry snapshot is committed:
                    // context preparation before worker execution is itself a writer.
                    if pending_phase.is_none() {
                        // Restored review/fix phases bypass the normal todo selector.
                        crate::coordinator::worker_activity::ensure_available(
                            repo_root,
                            &registry_snapshot,
                            &task_snapshot,
                        )?;
                        pending_phase = Some((task_snapshot, mode, transition));
                        progressed = true;
                    }
                    continue;
                }
                if !state
                    .phase_job
                    .as_ref()
                    .is_some_and(|job| job.task.id == task_id && job.is_finished())
                {
                    continue;
                }
                let mut job = state.phase_job.take().expect("finished phase exists");
                collected_owner = job.owner_guard.take();
                let outcome = job.finish().await;
                job.drain_logs(logger);
                // Never apply a result to a replacement worktree/branch or a
                // task changed by the operator while the phase was running.
                if !job.matches_task(&task_snapshot) {
                    append_coordinator_event(
                        repo_root,
                        EventKind::PhaseResultStale,
                        &task_id,
                        mode,
                        "discarded",
                        "Task state, branch or worktree changed during phase; result not applied",
                    )?;
                    continue;
                }
                if mode == "review" {
                    let reviewed_commit = job.reviewed_commit.clone();
                    let (mut review_result, attempts) = match outcome? {
                        super::phase_job::PhaseOutcome::Review(execution) => {
                            (execution.outcome, execution.attempts)
                        }
                        _ => {
                            return Err(MaccError::Validation(
                                "Unexpected phase worker outcome".into(),
                            ))
                        }
                    };
                    if review_result.is_ok()
                        && crate::coordinator::decisions::policy(repo_root)?.enabled
                    {
                        let attestation = super::phase_runner::attest_review(
                            repo_root,
                            &task_snapshot,
                            reviewed_commit.as_deref().unwrap_or_default(),
                        );
                        if let Err(error) = attestation {
                            review_result = Err(error.to_string());
                        }
                    }
                    let mut current = TaskRegistry::from_value(&registry)?;
                    if let Some(task) = current.find_task_mut(&task_id) {
                        task.task_runtime.settle_review_attempts(attempts);
                        if attempts > 0 && review_result.is_err() {
                            task.task_runtime.mark_incomplete_review(false);
                        }
                        if let Some(review) = &mut task.task_runtime.retained_review {
                            review.approved_commit = match &review_result {
                                Ok(coordinator_engine::ReviewVerdict::Ok) => reviewed_commit,
                                _ => None,
                            };
                        }
                    }
                    registry = current.to_value()?;
                    match review_result {
                        Ok(verdict) => {
                            let verdict_status = match verdict {
                                coordinator_engine::ReviewVerdict::Ok => "ok",
                                coordinator_engine::ReviewVerdict::ChangesRequested => {
                                    "changes_requested"
                                }
                            };
                            append_coordinator_event(
                                repo_root,
                                EventKind::ReviewDone,
                                &task_id,
                                "review",
                                verdict_status,
                                &format!("Review verdict for task {}: {}", task_id, verdict_status),
                            )?;
                            coordinator_engine::apply_phase_outcome_in_registry(
                                &mut registry,
                                &task_id,
                                mode,
                                transition,
                                Some(verdict),
                                None,
                                &now,
                            )?;
                            if verdict_status == "changes_requested" {
                                super::compliance_diagnostic::handoff(
                                    repo_root,
                                    &mut registry,
                                    &task_id,
                                )?;
                            }
                        }
                        Err(reason) => {
                            if is_tool_unavailability_error(&reason) {
                                handle_phase_tool_unavailability(
                                    repo_root,
                                    &mut registry,
                                    state,
                                    &task_snapshot,
                                    &task_id,
                                    mode,
                                    &reason,
                                    coordinator_tool_override,
                                    &now,
                                    &enabled_tools,
                                    logger,
                                )?;
                            } else {
                                coordinator_engine::apply_phase_outcome_in_registry(
                                    &mut registry,
                                    &task_id,
                                    mode,
                                    transition,
                                    None,
                                    Some(&reason),
                                    &now,
                                )?;
                                super::diagnostic_delivery::attach(
                                    repo_root,
                                    &mut registry,
                                    &task_id,
                                    &reason,
                                )?;
                            }
                        }
                    }
                } else {
                    let result = match outcome? {
                        super::phase_job::PhaseOutcome::Other(result) => result,
                        _ => {
                            return Err(MaccError::Validation(
                                "Unexpected phase worker outcome".into(),
                            ))
                        }
                    };
                    match result {
                        Ok(_) => coordinator_engine::apply_phase_outcome_in_registry(
                            &mut registry,
                            &task_id,
                            mode,
                            transition,
                            None,
                            None,
                            &now,
                        )?,
                        Err(reason) => {
                            if is_tool_unavailability_error(&reason) {
                                handle_phase_tool_unavailability(
                                    repo_root,
                                    &mut registry,
                                    state,
                                    &task_snapshot,
                                    &task_id,
                                    mode,
                                    &reason,
                                    coordinator_tool_override,
                                    &now,
                                    &enabled_tools,
                                    logger,
                                )?;
                            } else {
                                coordinator_engine::apply_phase_outcome_in_registry(
                                    &mut registry,
                                    &task_id,
                                    mode,
                                    transition,
                                    None,
                                    Some(&reason),
                                    &now,
                                )?;
                            }
                        }
                    }
                }
                if job.needs_context_refresh() {
                    let mut typed = TaskRegistry::from_value(&registry)?;
                    if let Some(task) = typed
                        .find_task_mut(&task_id)
                        .filter(|t| t.state == "blocked")
                    {
                        task.task_runtime
                            .extra
                            .insert("native_context_refresh".into(), serde_json::json!(true));
                        task.task_runtime
                            .extra
                            .insert("decision_wait".into(), serde_json::json!("context_refresh"));
                    }
                    registry = typed.to_value()?;
                }
                if crate::coordinator::decisions::policy(repo_root)?.enabled {
                    let current = crate::coordinator::decisions::registry(repo_root)?;
                    let mut typed = TaskRegistry::from_value(&registry)?;
                    if let (Some(source), Some(target)) =
                        (current.find_task(&task_id), typed.find_task_mut(&task_id))
                    {
                        for key in [
                            "decision_context",
                            "decision_has_bindings",
                            "decision_bindings_digest",
                        ] {
                            if let Some(v) = source.task_runtime.extra.get(key) {
                                target.task_runtime.extra.insert(key.into(), v.clone());
                            }
                        }
                    }
                    registry = typed.to_value()?;
                }
                if mode == "review" {
                    super::compliance_diagnostic::attach(repo_root, &mut registry, &task_id)?;
                }
                if mode == "fix" {
                    crate::coordinator::conflict_repair::after_fix(
                        repo_root,
                        &mut registry,
                        &task_id,
                    )?;
                }
                note_unapplicable_phase_outcome(repo_root, &registry, &task_id, mode, logger);
                note_out_of_scope_precondition(repo_root, &registry, &task_id, logger);
                progressed = true;
            }
            coordinator_engine::AdvanceTaskAction::QueueMerge {
                task_id,
                branch,
                base,
                merge_context,
            } => {
                if let Err(error) = crate::coordinator::decisions::check_merge_receipt(
                    repo_root,
                    &task_id,
                    merge_context.review_skipped_at_limit,
                ) {
                    let mut typed = TaskRegistry::from_value(&registry)?;
                    if let Some(task) = typed.find_task_mut(&task_id) {
                        task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
                        task.task_runtime
                            .set_status(crate::coordinator::RuntimeStatus::Idle);
                        task.task_runtime.set_last_error_details(
                            "DM_CONTEXT",
                            "decisions",
                            error.to_string(),
                        );
                    }
                    registry = typed.to_value()?;
                    progressed = true;
                    continue;
                }
                // Only one merge at a time — all merges operate on the same
                // repo_root so concurrent merges cause races (dirty worktree,
                // git lock conflicts, lost merge results).  Remaining merges
                // will be picked up in the next advance cycle.
                if !state.active_merge_jobs.is_empty() {
                    if let Some(log) = logger {
                        let _ = log.note(format!(
                            "- Merge deferred task={} reason=another_merge_active",
                            task_id
                        ));
                    }
                    continue;
                }
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Merge start task={} branch={} base={}",
                        task_id, branch, base
                    ));
                }
                if merge_context.review_skipped_at_limit {
                    append_coordinator_event(
                        repo_root,
                        EventKind::PhaseSkipped,
                        &task_id,
                        "review",
                        "skipped",
                        "Review limit reached; proceeding to merge without another review",
                    )?;
                }
                let repo = repo_root.to_path_buf();
                let task_for_worker = task_id.clone();
                let branch_for_worker = branch.clone();
                let base_for_worker = base.clone();

                let merge_ai_fix = env_cfg.merge_ai_fix.unwrap_or(cfg.merge_ai_fix);
                let merge_hook_timeout = env_cfg
                    .merge_hook_timeout_seconds
                    .or(Some(cfg.merge_hook_timeout_seconds));

                coordinator_runtime::spawn_merge_job(
                    &task_id,
                    &state.merge_event_tx,
                    &mut state.merge_join_set,
                    merge_timeout,
                    move || {
                        super::phase_runner::record_phase_dispatch(
                            &repo,
                            &task_for_worker,
                            "merge",
                            None,
                        );
                        coordinator_runtime::merge_task_with_policy_native(
                            &repo,
                            &task_for_worker,
                            &branch_for_worker,
                            &base_for_worker,
                            merge_ai_fix,
                            merge_hook_timeout,
                            &merge_context,
                            |event_type, task_id, phase, status, message, severity| {
                                let _ = append_coordinator_event_with_severity(
                                    &repo, event_type, task_id, phase, status, message, severity,
                                );
                            },
                        )
                    },
                )
                .await?;
                state.active_merge_jobs.insert(
                    task_id.clone(),
                    CoordinatorMergeJob {
                        started_at: std::time::Instant::now(),
                    },
                );
                if let Some(log) = logger {
                    let _ = log.note(format!("- Merge queued task={}", task_id));
                }
                progressed = true;
            }
            coordinator_engine::AdvanceTaskAction::BlockReviewBudget { task_id } => {
                let mut typed = TaskRegistry::from_value(&registry)?;
                let task = typed.find_task_mut(&task_id).expect("planned task exists");
                let reason = crate::coordinator::review_budget::block(
                    task,
                    max_review_cycles.expect("only a bounded review budget can be exhausted"),
                    &now,
                );
                append_coordinator_event(
                    repo_root,
                    EventKind::TaskBlocked,
                    &task_id,
                    task.current_phase(),
                    "blocked",
                    &reason,
                )?;
                crate::coordinator::task_selector::reconcile_after_edit(&mut typed, &task_id, &now);
                registry = typed.to_value()?;
                progressed = true;
            }
            coordinator_engine::AdvanceTaskAction::BlockNoBranch { task_id } => {
                // Task reached merge-ready state but has no branch (worktree
                // cleared by ghost cleanup before the completion was applied).
                // Transition to blocked so the coordinator can make progress
                // instead of spinning with active > 0 forever.
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Blocking task={} reason=no_branch_after_completion",
                        task_id
                    ));
                }
                let _ = coordinator_engine::apply_merge_result_in_registry(
                    &mut registry,
                    &task_id,
                    false,
                    "no branch recorded after completion; worktree was cleared by ghost cleanup",
                    &now,
                );
                progressed = true;
            }
        }
    }
    if progressed {
        if let Some(log) = logger {
            let _ = log.note("- Advance done".to_string());
        }
    }
    let mut phase_owner = None;
    if let Some((task, mode, _)) = pending_phase.as_mut() {
        phase_owner = Some(super::phase_owner::reserve(repo_root, &task.id)?);
        // Publish the running phase in the same snapshot as the launch intent.
        let mut current = TaskRegistry::from_value(&registry)?;
        let stored = current
            .find_task_mut(&task.id)
            .expect("planned task exists");
        if *mode == "review" {
            crate::coordinator::review_budget::reserve(
                stored,
                max_review_cycles,
                phase_runner_max_attempts,
            )?;
        } else if *mode == "fix" {
            crate::coordinator::review_budget::prepare_fix(stored, max_review_cycles)?;
        }
        stored
            .task_runtime
            .start_phase(mode, &now_iso_coordinator());
        *task = stored.clone();
        registry = current.to_value()?;
    }
    recompute_resource_locks_from_tasks(&mut registry);
    set_registry_updated_at(&mut registry);
    crate::coordinator::state::coordinator_state_registry_save(
        repo_root,
        &BTreeMap::new(),
        &registry,
    )?;
    drop(collected_owner);
    if let Some((task, mode, transition)) = pending_phase {
        let mut job = super::phase_job::PhaseJob::start(
            repo_root.to_path_buf(),
            task,
            mode,
            transition,
            coordinator_tool_override.map(str::to_owned),
            phase_runner_max_attempts,
            state.activity_wake.clone(),
        );
        job.owner_guard = phase_owner;
        state.phase_job = Some(job);
    }
    Ok(coordinator_engine::AdvanceResult {
        progressed,
        blocked_merge,
    })
}

/// Announce a phase result the FSM could not apply: the task was blocked
/// (E910) instead of aborting the run, and the operator must know why.
fn note_unapplicable_phase_outcome(
    repo_root: &Path,
    registry: &serde_json::Value,
    task_id: &str,
    mode: &str,
    logger: Option<&dyn CoordinatorLog>,
) {
    let Some(task) = TaskRegistry::from_value(registry)
        .ok()
        .and_then(|typed| typed.find_task(task_id).cloned())
    else {
        return;
    };
    if task.task_runtime.last_error_code.as_deref()
        != Some(coordinator_engine::E910_PHASE_OUTCOME_UNAPPLICABLE)
        || task.state != "blocked"
    {
        return;
    }
    let message = task
        .task_runtime
        .last_error_message
        .clone()
        .unwrap_or_default();
    let _ = append_coordinator_event_with_severity(
        repo_root,
        EventKind::PhaseOutcomeUnapplicable,
        task_id,
        mode,
        "blocked",
        &message,
        "blocking",
    );
    if let Some(log) = logger {
        let _ = log.note(format!("- {message}"));
    }
}

/// Announce a precondition stop whose fix lies outside the task's change
/// scope: it needs a repair in another module, which retrying or unblocking
/// the task cannot provide.
fn note_out_of_scope_precondition(
    repo_root: &Path,
    registry: &serde_json::Value,
    task_id: &str,
    logger: Option<&dyn CoordinatorLog>,
) {
    let Some(task) = TaskRegistry::from_value(registry)
        .ok()
        .and_then(|typed| typed.find_task(task_id).cloned())
    else {
        return;
    };
    let Some(paths) = task
        .task_runtime
        .extra
        .get(crate::coordinator::precondition_scope::OUT_OF_SCOPE_FIX_KEY)
        .and_then(|v| v.get("paths"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|paths| !paths.is_empty())
    else {
        return;
    };
    let message = crate::coordinator::precondition_scope::out_of_scope_note(task_id, &paths);
    let _ = append_coordinator_event_with_severity(
        repo_root,
        EventKind::PreconditionOutOfScope,
        task_id,
        task.task_runtime.current_phase.as_deref().unwrap_or("dev"),
        "out_of_scope",
        &message,
        "warning",
    );
    if let Some(log) = logger {
        let _ = log.note(format!("- {message}"));
    }
}

pub async fn monitor_active_jobs_native(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &mut CoordinatorRunState,
    max_attempts: usize,
    phase_timeout_seconds: usize,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<Option<(String, String)>> {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    ensure_performer_ipc_listener(repo_root, state, logger).await?;
    consume_runtime_events(repo_root, state, logger)?;
    apply_runtime_event_bus_updates(repo_root, env_cfg, coordinator, state, logger)?;
    crate::coordinator::control::drain(repo_root, env_cfg, coordinator, state);
    apply_stale_heartbeat_policy(repo_root, env_cfg, coordinator, logger)?;
    force_kill_stale_failures(repo_root, env_cfg, coordinator, state, logger)?;
    let retry_codes = resolve_error_code_retry_list(env_cfg, coordinator);
    let retry_max = resolve_error_code_retry_max(env_cfg, coordinator);
    loop {
        match state
            .pending_job_event
            .take()
            .map(Ok)
            .unwrap_or_else(|| state.event_rx.try_recv())
        {
            Ok(evt) => {
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Lifecycle task={} stage=monitor status=job_exit_received success={} detail={}",
                        evt.task_id, evt.success, evt.status_text
                    ));
                }
                let maybe_job = state.active_jobs.remove(&evt.task_id);
                let Some(job) = maybe_job else {
                    continue;
                };
                state.last_session_activity_at.insert(
                    job.worktree_path.to_string_lossy().to_string(),
                    chrono::Utc::now().timestamp(),
                );
                let mut registry = crate::coordinator::state::coordinator_state_registry_load(
                    repo_root,
                    &BTreeMap::new(),
                )?;
                if evt.completion_details_source.as_deref() == Some("native_context_refresh") {
                    if let Some(task) = registry
                        .get_mut("tasks")
                        .and_then(serde_json::Value::as_array_mut)
                        .and_then(|tasks| tasks.iter_mut().find(|t| t["id"] == evt.task_id))
                    {
                        task["task_runtime"]["native_context_refresh"] = serde_json::json!(true);
                    }
                }
                // Only invocation-scoped native provider evidence may be normalized.
                let normalizer_input = evt.normalizer_input.clone();
                let completion = coordinator_engine::apply_job_completion_in_registry(
                    &mut registry,
                    &evt.task_id,
                    &coordinator_engine::JobCompletionInput {
                        success: evt.success,
                        attempt: job.attempt,
                        max_attempts: max_attempts.max(1),
                        timed_out: evt.timed_out,
                        phase_timeout_seconds,
                        elapsed_seconds: job.started_at.elapsed().as_secs(),
                        status_text: evt.status_text.clone(),
                        completion_kind: evt.completion_kind,
                        error_code: evt.error_code.clone(),
                        error_origin: evt.error_origin.clone(),
                        error_message: evt.error_message.clone(),
                        result_explanation: evt.result_explanation.clone(),
                        unmet_preconditions: evt.unmet_preconditions.clone(),
                        auto_retry_error_codes: retry_codes.clone(),
                        auto_retry_max: retry_max,
                        backoff_base_seconds: resolve_rate_limit_backoff_base_seconds(
                            env_cfg,
                            coordinator,
                        ),
                        backoff_max_seconds: resolve_rate_limit_backoff_max_seconds(
                            env_cfg,
                            coordinator,
                        ),
                        normalizer_input,
                    },
                    &state.normalizer_registry,
                    &now_iso_coordinator(),
                )?;
                if evt.success {
                    crate::coordinator::delivery_evidence::attach_reference_completion(
                        &mut registry,
                        &evt.task_id,
                        repo_root,
                        &job.base_branch,
                    )?;
                }
                if let Some(verdict) = evt.gate_verdict {
                    coordinator_engine::set_task_gate_verdict_in_registry(
                        &mut registry,
                        &evt.task_id,
                        verdict,
                    )?;
                }
                if let Some(log) = logger {
                    if let Some(source) = evt.completion_details_source.as_deref() {
                        let _ = log.note(format!(
                            "- completion details source={} task={} kind={}",
                            source,
                            evt.task_id,
                            evt.completion_kind
                                .map(|kind| kind.as_str())
                                .unwrap_or("unknown")
                        ));
                    }
                    let _ = log.note(format!(
                        "- Lifecycle task={} stage=monitor status=completion_applied new_state={} should_retry={}",
                        evt.task_id, completion.status_label, completion.should_retry
                    ));
                }
                let refreshed_session_id = refresh_task_active_session_id_in_registry(
                    &mut registry,
                    repo_root,
                    &evt.task_id,
                    &job.tool,
                    &job.worktree_path,
                )?;
                let active_session_id = refreshed_session_id
                    .or_else(|| task_active_session_id_from_registry(&registry, &evt.task_id));
                recompute_resource_locks_from_tasks(&mut registry);
                set_registry_updated_at(&mut registry);
                crate::coordinator::state::coordinator_state_registry_save(
                    repo_root,
                    &BTreeMap::new(),
                    &registry,
                )?;

                // Release any active session leases associated with this finished job.
                // Ensures sessions don't remain stuck "active" when performers fail or exit without cleanup.
                if let Ok(released_sessions) =
                    crate::coordinator::session_manager::release_job_sessions(
                        repo_root,
                        Some(&job.tool),
                        Some(&job.worktree_path),
                        Some(&evt.task_id),
                    )
                {
                    for rel in released_sessions {
                        let _ = crate::coordinator::helpers::append_session_event(
                            repo_root,
                            EventKind::SessionReleased,
                            rel.task_id.as_deref().unwrap_or(&evt.task_id),
                            &rel.tool_id,
                            &rel.session_id,
                            rel.owner_pid,
                            "job_completed",
                        );
                    }
                }

                if let Some(reason) = crate::coordinator::helpers::integrity_pause_reason(
                    &job.worktree_path,
                    &job.base_branch,
                    evt.error_code.as_deref(),
                    evt.error_message.as_deref().unwrap_or(&evt.status_text),
                ) {
                    let _ = append_coordinator_event_with_severity(
                        repo_root,
                        EventKind::CoordinatorDiagnostic,
                        &evt.task_id,
                        "dev",
                        "needs_operator_review",
                        &reason,
                        "blocking",
                    );
                    if let Some(log) = logger {
                        let _ = log.note(format!("- Integrity guard: {}: {reason}", evt.task_id));
                    }
                    return Ok(Some((evt.task_id.clone(), reason)));
                }

                let completion_event_message = format!(
                    "task {} completed status={} attempt={} detail={}",
                    evt.task_id, completion.status_label, job.attempt, evt.status_text
                );
                let _ = append_task_lifecycle_event_with_session(
                    repo_root,
                    EventKind::TaskCompleted,
                    &evt.task_id,
                    "dev",
                    completion.status_label,
                    &completion_event_message,
                    active_session_id.as_deref(),
                );
                aggregate_performer_logs_after_completion(repo_root, &evt.task_id, logger);
                if completion.status_label == "precondition_unmet" {
                    note_out_of_scope_precondition(repo_root, &registry, &evt.task_id, logger);
                }
                // RL-ROUTE-005 / RL-THROTTLE-006: maintain throttle registry and
                // adjust effective concurrency based on rate-limit signals.
                if matches!(
                    completion.status_label,
                    "rate_limit_backoff" | "quota_exhausted_requeue"
                ) {
                    // Extract the throttle state written by the engine and
                    // cache it in the volatile registry so `pick_tool()` can
                    // skip this tool on the next dispatch cycle.
                    let task_typed = crate::coordinator::model::TaskRegistry::from_value(&registry)
                        .ok()
                        .and_then(|reg| reg.tasks.into_iter().find(|t| t.id == evt.task_id));
                    if let Some(task) = task_typed {
                        if let Some(ts_val) = task.task_runtime.extra.get("throttle_state") {
                            if let Ok(ts) = serde_json::from_value::<
                                crate::coordinator::rate_limit::ToolThrottleState,
                            >(ts_val.clone())
                            {
                                let key = ts.tool_id.clone();
                                state.throttle_registry.insert(key.clone(), ts);
                                persist_throttle_registry(
                                    repo_root,
                                    &state.throttle_registry,
                                    &key,
                                )?;
                            }
                        }
                    }
                    if completion.status_label == "rate_limit_backoff"
                        && resolve_rate_limit_throttle_parallel(env_cfg, coordinator)
                    {
                        let new_val = state.reduce_parallel();
                        let msg = format!(
                            "concurrency_adjusted task={} tool={} reason=rate_limit_backoff effective_max_parallel={}",
                            evt.task_id, job.tool, new_val
                        );
                        let _ = append_coordinator_event_with_severity(
                            repo_root,
                            EventKind::ConcurrencyAdjusted,
                            &evt.task_id,
                            "dev",
                            "info",
                            &msg,
                            "info",
                        );
                        if let Some(log) = logger {
                            let _ = log.note(format!("- {}", msg));
                        }
                    }
                } else if evt.success || completion.completion_kind.is_some() {
                    // RL-ROUTE-005: the tool ran and answered — with success or
                    // with a structured report such as precondition_unmet — so
                    // clear an expired throttle, or one recorded before this job
                    // started (a stale cooldown must not block redispatch).
                    let now_ts = chrono::Utc::now().timestamp().max(0) as u64;
                    let job_started_at = now_ts.saturating_sub(job.started_at.elapsed().as_secs());
                    let assigned = crate::coordinator::quota_scope::assigned(
                        &registry,
                        &evt.task_id,
                        &job.tool,
                    );
                    let key = if state.throttle_registry.contains_key(&job.tool) {
                        job.tool.clone()
                    } else {
                        assigned
                    };
                    if state.throttle_registry.get(&key).is_some_and(|entry| {
                        crate::coordinator::rate_limit::job_clears_throttle(
                            entry,
                            job_started_at,
                            now_ts,
                        )
                    }) {
                        state.throttle_registry.remove(&key);
                        persist_throttle_registry(repo_root, &state.throttle_registry, &key)?;
                        if resolve_rate_limit_throttle_parallel(env_cfg, coordinator) {
                            let new_val = state.restore_parallel();
                            let msg = format!(
                                "concurrency_adjusted task={} tool={} reason=rate_limit_cleared effective_max_parallel={}",
                                evt.task_id, job.tool, new_val
                            );
                            let _ = append_coordinator_event_with_severity(
                                repo_root,
                                EventKind::ConcurrencyAdjusted,
                                &evt.task_id,
                                "dev",
                                "info",
                                &msg,
                                "info",
                            );
                            if let Some(log) = logger {
                                let _ = log.note(format!("- {}", msg));
                            }
                        }
                    }
                }
                if completion.status_label == "auto_retry" {
                    if let Some(log) = logger {
                        let _ = log.note(format!(
                            "- Task {} auto-retry queued detail={}",
                            evt.task_id, completion.detail
                        ));
                    }
                } else if completion.should_retry {
                    let typed = TaskRegistry::from_value(&registry)?;
                    let task = typed.find_task(&evt.task_id).ok_or_else(|| {
                        MaccError::Validation(format!("Retry task {} disappeared", evt.task_id))
                    })?;
                    crate::coordinator::worker_activity::ensure_available(repo_root, &typed, task)?;
                    let claim_id = task.task_runtime.claim_id.clone().unwrap_or_default();
                    let epoch = task.task_runtime.coordinator_epoch.unwrap_or(0);
                    let salvage_attempt_msg = format!(
                        "pre-retry salvage check started task={} attempt={} status={}",
                        evt.task_id, job.attempt, completion.status_label
                    );
                    let _ = append_coordinator_event_with_severity(
                        repo_root,
                        EventKind::SalvageAttempt,
                        &evt.task_id,
                        "dev",
                        "started",
                        &salvage_attempt_msg,
                        "info",
                    );
                    let salvage_result = coordinator_engine::salvage_check_in_registry(
                        &mut registry,
                        &evt.task_id,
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
                                evt.task_id, job.base_branch
                            );
                            let _ = append_coordinator_event_with_severity(
                                repo_root,
                                EventKind::SalvageSuccess,
                                &evt.task_id,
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
                            continue;
                        }
                        coordinator_engine::SalvageResult::ConflictProceedRetry => {
                            let msg = format!(
                                "pre-retry salvage found commits but merge conflicted task={}; proceeding with retry",
                                evt.task_id
                            );
                            let _ = append_coordinator_event_with_severity(
                                repo_root,
                                EventKind::SalvageConflict,
                                &evt.task_id,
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
                                evt.task_id
                            );
                            let _ = append_coordinator_event_with_severity(
                                repo_root,
                                EventKind::SalvageNoCommits,
                                &evt.task_id,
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
                    let task_id = evt.task_id.clone();
                    let current_exe = std::env::current_exe().map_err(|e| {
                        MaccError::Validation(format!(
                            "Failed to resolve current executable path: {}",
                            e
                        ))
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
                            evt.task_id,
                            job.attempt + 1
                        ));
                    }
                } else if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Task {} completion status={} attempt={} detail={}",
                        evt.task_id, completion.status_label, job.attempt, evt.status_text
                    ));
                }
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
    while let Some(joined) = state.join_set.try_join_next() {
        let _ = joined;
    }
    Ok(None)
}

pub fn apply_runtime_event_bus_updates(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    let cursor = state.replay_cursor.take();
    let updated = apply_pending_runtime_events(repo_root, env_cfg, coordinator, state, logger)?;
    if let Some(id) = cursor {
        let paths = crate::ProjectPaths::from_root(repo_root);
        let store = crate::coordinator_storage::SqliteStorage::new(
            crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&paths),
        );
        store.open()?.execute(
            "INSERT INTO event_cursor(stream,last_event_id,last_read_at)
             SELECT 'coordinator',event_id,?2 FROM events WHERE event_id=?1
             ON CONFLICT(stream) DO UPDATE SET last_event_id=excluded.last_event_id,last_read_at=excluded.last_read_at",
            [id, chrono::Utc::now().to_rfc3339()],
        ).map_err(|e| MaccError::Storage {backend:"sqlite",message:e.to_string()})?;
    }
    Ok(updated)
}

fn apply_pending_runtime_events(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    #[derive(Default)]
    struct PendingRuntimeUpdate {
        status: Option<String>,
        phase: Option<String>,
        last_error: Option<String>,
        error_code: Option<String>,
        error_origin: Option<String>,
        /// True when a terminal failure IPC event was received for this task.
        failure_signaled: bool,
    }

    let mut runtime_updates: HashMap<String, PendingRuntimeUpdate> = HashMap::new();
    let mut replay = std::mem::take(&mut state.replay_events).into_iter();
    loop {
        let next = replay
            .next()
            .map(Ok)
            .unwrap_or_else(|| state.runtime_event_bus_rx.try_recv());
        match next {
            Ok(event) => {
                // Heartbeats arrive every few seconds per performer and carry no news:
                // they would make up most of the run log.
                if let Some(log) = logger.filter(|_| {
                    !matches!(event.kind, CoordinatorRuntimeEventKind::Heartbeat { .. })
                }) {
                    let event_type = match &event.kind {
                        CoordinatorRuntimeEventKind::Heartbeat { .. } => "heartbeat",
                        CoordinatorRuntimeEventKind::TaskDispatched { .. } => "task_dispatched",
                        CoordinatorRuntimeEventKind::TaskCompleted { .. } => "task_completed",
                        CoordinatorRuntimeEventKind::Progress { .. } => "progress",
                        CoordinatorRuntimeEventKind::PhaseResult { .. } => "phase_result",
                        CoordinatorRuntimeEventKind::Failed { .. } => "failed",
                        // L4-EVENTS-001: reliability observability events are
                        // informational; no runtime state update is needed.
                        CoordinatorRuntimeEventKind::SalvageAttempted { .. } => "salvage_attempted",
                        CoordinatorRuntimeEventKind::SalvageMerged { .. } => "salvage_merged",
                        CoordinatorRuntimeEventKind::SalvageFailed { .. } => "salvage_failed",
                        CoordinatorRuntimeEventKind::MergeGateChecked { .. } => {
                            "merge_gate_checked"
                        }
                        CoordinatorRuntimeEventKind::MergeGateMerged { .. } => "merge_gate_merged",
                        CoordinatorRuntimeEventKind::BranchTaggedAbandoned { .. } => {
                            "branch_tagged_abandoned"
                        }
                        CoordinatorRuntimeEventKind::SyncUnmergedBranchFound { .. } => {
                            "sync_unmerged_branch_found"
                        }
                        CoordinatorRuntimeEventKind::SyncUnmergedBranchMerged { .. } => {
                            "sync_unmerged_branch_merged"
                        }
                        CoordinatorRuntimeEventKind::WorktreeHealthCheckFailed { .. } => {
                            "worktree_health_check_failed"
                        }
                        CoordinatorRuntimeEventKind::WorktreeOrphanCleaned { .. } => {
                            "worktree_orphan_cleaned"
                        }
                        CoordinatorRuntimeEventKind::DispatchRetryLimitReached { .. } => {
                            "dispatch_retry_limit_reached"
                        }
                    };
                    let _ = log.note(format!(
                        "- performer event received task={} type={} source={}",
                        event.task_id, event_type, event.source
                    ));
                }
                match event.kind {
                    // Older event logs contain pulses. Replay them through the same
                    // telemetry projection as IPC, never into a task by ID alone.
                    CoordinatorRuntimeEventKind::Heartbeat {
                        claim_id,
                        run_id,
                        phase,
                        attempt_key,
                        ..
                    } => {
                        if let Ok(time) = event.ts.parse() {
                            use crate::coordinator_storage::{
                                CoordinatorStoragePaths, SqliteStorage,
                            };
                            let paths = crate::ProjectPaths::from_root(repo_root);
                            let store = SqliteStorage::new(
                                CoordinatorStoragePaths::from_project_paths(&paths),
                            );
                            store.record_worker_heartbeat(
                                &event.task_id,
                                claim_id.as_deref().unwrap_or_default(),
                                run_id.as_deref().unwrap_or_default(),
                                phase.as_deref().unwrap_or_default(),
                                &attempt_key,
                                time,
                            )?;
                        }
                    }
                    CoordinatorRuntimeEventKind::TaskDispatched { .. }
                    | CoordinatorRuntimeEventKind::TaskCompleted { .. } => {}
                    CoordinatorRuntimeEventKind::Progress {
                        status,
                        phase,
                        message,
                    } => {
                        let update = runtime_updates.entry(event.task_id.clone()).or_default();
                        update.status = Some(status);
                        if let Some(phase) = phase {
                            update.phase = Some(phase);
                        }
                        if let Some(message) = message {
                            update.last_error = Some(message);
                        }
                    }
                    CoordinatorRuntimeEventKind::PhaseResult {
                        status,
                        phase,
                        message,
                    } => {
                        let update = runtime_updates.entry(event.task_id.clone()).or_default();
                        if let Some(log) = logger {
                            let _ = log.note(format!(
                                "- performer phase_result persisted task={} source={} status={}",
                                event.task_id, event.source, status
                            ));
                        }
                        update.status = Some(status);
                        if let Some(phase) = phase {
                            update.phase = Some(phase);
                        }
                        if let Some(message) = message {
                            update.last_error = Some(message);
                        }
                    }
                    CoordinatorRuntimeEventKind::Failed {
                        phase,
                        message,
                        code,
                        origin,
                    } => {
                        let update = runtime_updates.entry(event.task_id.clone()).or_default();
                        if code.is_some() {
                            update.error_code = code;
                        }
                        if origin.is_some() {
                            update.error_origin = origin;
                        }
                        update.failure_signaled = true;
                        update.status = Some(
                            crate::coordinator::RuntimeStatus::Failed
                                .as_str()
                                .to_string(),
                        );
                        if let Some(phase) = phase {
                            update.phase = Some(phase);
                        }
                        if let Some(message) = message {
                            update.last_error = Some(message);
                        }
                    }
                    // L4-EVENTS-001: reliability observability events — no
                    // runtime state update required; they are informational.
                    CoordinatorRuntimeEventKind::SalvageAttempted { .. }
                    | CoordinatorRuntimeEventKind::SalvageMerged { .. }
                    | CoordinatorRuntimeEventKind::SalvageFailed { .. }
                    | CoordinatorRuntimeEventKind::MergeGateChecked { .. }
                    | CoordinatorRuntimeEventKind::MergeGateMerged { .. }
                    | CoordinatorRuntimeEventKind::BranchTaggedAbandoned { .. }
                    | CoordinatorRuntimeEventKind::SyncUnmergedBranchFound { .. }
                    | CoordinatorRuntimeEventKind::SyncUnmergedBranchMerged { .. }
                    | CoordinatorRuntimeEventKind::WorktreeHealthCheckFailed { .. }
                    | CoordinatorRuntimeEventKind::WorktreeOrphanCleaned { .. }
                    | CoordinatorRuntimeEventKind::DispatchRetryLimitReached { .. } => {}
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Runtime event bus lagged skipped={} events; continuing with newest",
                        skipped
                    ));
                }
                continue;
            }
        }
    }

    if runtime_updates.is_empty() {
        return Ok(0);
    }

    let registry_value =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())?;
    let mut registry = TaskRegistry::from_value(&registry_value)?;
    let mut updated = 0usize;
    for task in &mut registry.tasks {
        let Some(update) = runtime_updates.get(task.id.as_str()) else {
            continue;
        };
        // A late transport delivery must not replace a governed block or reopen a delivered task.
        if matches!(task.state.as_str(), "blocked" | "merged" | "done") {
            continue;
        }
        // A performer can outlive the engine that launched it. The new engine has
        // no child waiter to complete its failed job, including after startup.
        if update.failure_signaled
            && task.is_active()
            && task.has_worktree_attached()
            && task.current_phase() == "dev"
            && task.task_runtime.performer_group.is_some()
            && !state.active_jobs.contains_key(&task.id)
        {
            task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
            task.touch_state_changed(&now_iso_coordinator());
        }
        let runtime = task.ensure_runtime();
        if let Some(status) = &update.status {
            runtime.status = Some(status.clone());
            if matches!(status.as_str(), "phase_done" | "failed" | "stale" | "idle") {
                runtime.pid = None;
            }
        }
        if let Some(phase) = &update.phase {
            runtime.current_phase = Some(phase.clone());
        }
        if update.failure_signaled {
            runtime.last_error_code.clone_from(&update.error_code);
            runtime.last_error_origin.clone_from(&update.error_origin);
        }
        if let Some(last_error) = &update.last_error {
            if update.failure_signaled {
                runtime.last_error_message = Some(last_error.clone());
            }
            runtime.last_error = Some(last_error.clone());
        }
        updated += 1;
    }
    if updated == 0 {
        return Ok(0);
    }

    registry.set_updated_at(now_iso_coordinator());
    crate::coordinator::state::coordinator_state_registry_save(
        repo_root,
        &BTreeMap::new(),
        &registry.to_value()?,
    )?;

    // Mark active jobs that received a terminal failure IPC signal so the
    // force-kill grace period timer starts.
    let grace_seconds = resolve_force_kill_grace_seconds(env_cfg, coordinator);
    for (task_id, update) in &runtime_updates {
        if update.failure_signaled {
            if let Some(job) = state.active_jobs.get_mut(task_id.as_str()) {
                if job.failure_signaled_at.is_none() {
                    job.failure_signaled_at = Some(std::time::Instant::now());
                    if let Some(log) = logger {
                        let _ = log.note(format!(
                            "- Force-kill grace timer started task={} pid={:?} grace={}s",
                            task_id,
                            job.group.as_ref().map(|g| g.leader),
                            grace_seconds,
                        ));
                    }
                }
            }
        }
    }

    if let Some(log) = logger {
        state.heartbeat_updates_since_log += updated;
        let should_log = state
            .last_heartbeat_log_at
            .map(|last| last.elapsed() >= std::time::Duration::from_secs(30))
            .unwrap_or(true);
        if should_log {
            let _ = log.note(format!(
                "- Runtime event bus updates applied count={} (30s window)",
                state.heartbeat_updates_since_log
            ));
            state.last_heartbeat_log_at = Some(std::time::Instant::now());
            state.heartbeat_updates_since_log = 0;
        }
    }

    Ok(updated)
}

/// Force-kill performer processes that signaled failure via IPC but did not
/// exit within the grace period ([`FORCE_KILL_GRACE_SECONDS`]).  Sends
/// SIGKILL via `kill(2)` using the stored PID.  The async wrapper in
/// `spawn_performer_job` will observe the child exit and emit the normal
/// `CoordinatorJobEvent`, so the regular state-transition path still fires.
fn force_kill_stale_failures(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    let grace_seconds = resolve_force_kill_grace_seconds(env_cfg, coordinator);
    let grace = std::time::Duration::from_secs(grace_seconds);
    let mut killed: Vec<String> = Vec::new();

    for (task_id, job) in &state.active_jobs {
        let Some(signaled_at) = job.failure_signaled_at else {
            continue;
        };
        if signaled_at.elapsed() < grace {
            continue;
        }
        if let Some(group) = &job.group {
            let pid = group.leader;
            if group.stop(false, std::time::Duration::ZERO)? == 0 {
                continue;
            }
            if let Some(log) = logger {
                let _ = log.note(format!(
                    "- Force-killed performer task={} pid={} reason=failure_signaled_grace_expired elapsed={:.1}s",
                    task_id,
                    pid,
                    signaled_at.elapsed().as_secs_f64(),
                ));
            }
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::ForceKill,
                task_id,
                "dev",
                "failed",
                &format!(
                    "Force-killed performer pid={} after failure IPC grace period ({}s) expired",
                    pid, grace_seconds
                ),
                "warning",
            );
            killed.push(task_id.clone());
            if let Ok(released) = crate::coordinator::session_manager::release_job_sessions(
                repo_root,
                Some(&job.tool),
                Some(&job.worktree_path),
                Some(task_id),
            ) {
                for rel in released {
                    let _ = crate::coordinator::helpers::append_session_event(
                        repo_root,
                        EventKind::SessionReleased,
                        task_id,
                        &rel.tool_id,
                        &rel.session_id,
                        rel.owner_pid,
                        "force_killed",
                    );
                }
            }
        } else if let Some(log) = logger {
            let _ = log.note(format!(
                "- Force-kill requested but no PID for task={} (already exited?)",
                task_id,
            ));
        }
    }

    // Clear the failure signal for killed processes so we don't re-kill.
    for task_id in &killed {
        if let Some(job) = state.active_jobs.get_mut(task_id.as_str()) {
            job.failure_signaled_at = None;
        }
    }
    Ok(())
}

pub fn consume_heartbeat_events(
    repo_root: &Path,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    consume_runtime_events(repo_root, state, logger)
}

pub fn consume_runtime_events(
    repo_root: &Path,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    if state.replay_cursor.is_some() {
        return Ok(0);
    }
    let project_paths = crate::ProjectPaths::from_root(repo_root);
    let storage_paths =
        crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&project_paths);
    let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
    let conn = sqlite.open()?;
    sqlite.init_schema(&conn)?;

    let sql_err = |e: rusqlite::Error| MaccError::Storage {
        backend: "sqlite",
        message: e.to_string(),
    };

    // Producer sequence numbers are local to a performer. A late terminal
    // event can have a lower sequence than the current cursor. Its pinned
    // event ID locates the SQLite insertion position even after pruning.
    let mut stmt = conn
        .prepare(
            "SELECT raw_json, event_id FROM events
         WHERE ingest_cursor > COALESCE((SELECT e.ingest_cursor FROM events e JOIN event_cursor c
            ON e.event_id=c.last_event_id WHERE c.stream='coordinator'),0)
         ORDER BY ingest_cursor",
        )
        .map_err(sql_err)?;
    let mapped_rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_err)?;
    drop(stmt);

    let mut events = Vec::new();
    let mut latest_event_id = None;
    for (raw, id) in mapped_rows {
        latest_event_id = Some(id);
        if let Ok(v) = serde_json::from_str::<crate::coordinator::CoordinatorEventRecord>(&raw) {
            if matches!(v.event_type.as_str(), "failed" | "phase_result")
                && v.claim_id.is_some()
                && !crate::coordinator_storage::performer_outbox::current_claim(&conn, &v)?
            {
                continue;
            }
            if let Some(runtime_event) = coordinator_runtime::raw_event_to_runtime_event(&v) {
                events.push(runtime_event);
            }
        }
    }

    let count = events.len();
    if let Some(log) = logger.filter(|_| count > 0) {
        let _ = log.note(format!(
            "- Recovery: replaying {count} persisted performer event(s)"
        ));
    }
    state.replay_events = events;
    state.replay_cursor = latest_event_id;

    Ok(count)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleHeartbeatAction {
    Retry,
    Block,
    Requeue,
}

pub fn apply_stale_heartbeat_policy(
    repo_root: &Path,
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    let stale_seconds = resolve_stale_heartbeat_seconds(env_cfg, coordinator);
    if stale_seconds == 0 {
        return Ok(0);
    }
    let action = resolve_stale_heartbeat_action(env_cfg, coordinator, logger);
    let now = chrono::Utc::now();
    let now_ts = now.timestamp();
    let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let registry_value =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())?;
    let mut registry = TaskRegistry::from_value(&registry_value)?;

    crate::coordinator_storage::refresh_worker_heartbeats(
        &crate::ProjectPaths::from_root(repo_root),
        &mut registry,
    )?;
    let mut stale_ids = Vec::new();
    for task in &mut registry.tasks {
        if task.runtime_status() != crate::coordinator::RuntimeStatus::Running {
            continue;
        }
        let phase = task.current_phase().to_string();
        let last_ts = task
            .task_runtime
            .last_heartbeat
            .as_deref()
            .filter(|v| !v.is_empty())
            .or(task.task_runtime.phase_started_at.as_deref())
            .or_else(|| {
                task.task_runtime
                    .started_at
                    .as_deref()
                    .filter(|v| !v.is_empty())
            })
            .or(task.updated_at.as_deref());
        let Some(last_ts) = last_ts else {
            continue;
        };
        let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(last_ts) else {
            continue;
        };
        let age = now_ts.saturating_sub(parsed.timestamp());
        if age <= stale_seconds as i64 {
            continue;
        }

        let task_id = task.id.clone();
        if task_id.is_empty() {
            continue;
        }

        let detail = format!(
            "stale heartbeat: last={} age={}s threshold={}s action={}",
            last_ts,
            age,
            stale_seconds,
            match action {
                StaleHeartbeatAction::Retry => "retry",
                StaleHeartbeatAction::Block => "block",
                StaleHeartbeatAction::Requeue => "requeue",
            }
        );

        match action {
            StaleHeartbeatAction::Block => {
                let runtime = task.ensure_runtime();
                runtime.status = Some("stale".to_string());
                runtime.pid = None;
                runtime.last_error = Some(detail.clone());
                task.state = "blocked".to_string();
            }
            StaleHeartbeatAction::Requeue => {
                let runtime = task.ensure_runtime();
                runtime.status = Some("idle".to_string());
                runtime.pid = None;
                runtime.current_phase = None;
                runtime.last_error = Some(detail.clone());
                task.state = "todo".to_string();
                task.assignee = None;
                task.claimed_at = None;
                task.worktree = None;
            }
            StaleHeartbeatAction::Retry => {
                let runtime = task.ensure_runtime();
                runtime.increment_retries();
                runtime.status = Some("idle".to_string());
                runtime.pid = None;
                runtime.current_phase = None;
                runtime.last_error = Some(detail.clone());
                task.state = "todo".to_string();
                task.assignee = None;
                task.claimed_at = None;
                task.worktree = None;
            }
        }

        task.updated_at = Some(now_iso.clone());
        task.state_changed_at = Some(now_iso.clone());
        stale_ids.push((task_id, phase));
    }

    if stale_ids.is_empty() {
        return Ok(0);
    }

    registry.recompute_resource_locks(&now_iso);
    registry.set_updated_at(now_iso.clone());
    crate::coordinator::state::coordinator_state_registry_save(
        repo_root,
        &BTreeMap::new(),
        &registry.to_value()?,
    )?;

    for (task_id, phase) in &stale_ids {
        let _ = append_coordinator_event(
            repo_root,
            EventKind::TaskRuntimeStale,
            task_id,
            phase,
            "stale",
            "stale heartbeat detected",
        );
        if action == StaleHeartbeatAction::Retry {
            let _ = append_coordinator_event(
                repo_root,
                EventKind::TaskRuntimeRetry,
                task_id,
                phase,
                "queued",
                "stale heartbeat retry queued",
            );
        } else if action == StaleHeartbeatAction::Requeue {
            let _ = append_coordinator_event(
                repo_root,
                EventKind::TaskRuntimeRequeue,
                task_id,
                phase,
                "queued",
                "stale heartbeat requeue queued",
            );
        }
    }

    if let Some(log) = logger {
        let _ = log.note(format!(
            "- Stale heartbeat policy applied count={} action={:?}",
            stale_ids.len(),
            action
        ));
    }

    Ok(stale_ids.len())
}

fn resolve_stale_heartbeat_seconds(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> usize {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .stale_in_progress_seconds
        .unwrap_or(cfg.stale_in_progress_seconds)
}

fn resolve_stale_heartbeat_action(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    logger: Option<&dyn CoordinatorLog>,
) -> StaleHeartbeatAction {
    let raw = env_cfg
        .stale_action
        .clone()
        .or_else(|| coordinator.and_then(|c| c.stale_action.clone()))
        .unwrap_or_else(|| "block".to_string())
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "retry" => StaleHeartbeatAction::Retry,
        "requeue" => StaleHeartbeatAction::Requeue,
        "block" => StaleHeartbeatAction::Block,
        other => {
            if let Some(log) = logger {
                let _ = log.note(format!(
                    "- Unknown stale heartbeat action '{}', defaulting to block",
                    other
                ));
            }
            StaleHeartbeatAction::Block
        }
    }
}

fn resolve_error_code_retry_list(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> Vec<String> {
    let raw = env_cfg
        .error_code_retry_list
        .clone()
        .or_else(|| coordinator.and_then(|c| c.error_code_retry_list.clone()))
        .unwrap_or_else(|| "E101,E102,E103,E301,E302,E303,E601,E603".to_string());
    raw.split(',')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

fn resolve_error_code_retry_max(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> usize {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .error_code_retry_max
        .unwrap_or(cfg.error_code_retry_max)
}

fn resolve_rate_limit_backoff_base_seconds(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> u64 {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .rate_limit_backoff_base_seconds
        .unwrap_or(cfg.rate_limit_backoff_base_seconds)
}

fn resolve_rate_limit_backoff_max_seconds(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> u64 {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .rate_limit_backoff_max_seconds
        .unwrap_or(cfg.rate_limit_backoff_max_seconds)
}

pub(super) fn resolve_rate_limit_fallback_enabled(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> bool {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .rate_limit_fallback_enabled
        .unwrap_or(cfg.rate_limit_fallback_enabled)
}

fn resolve_rate_limit_throttle_parallel(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> bool {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .rate_limit_throttle_parallel
        .unwrap_or(cfg.rate_limit_throttle_parallel)
}

fn resolve_force_kill_grace_seconds(
    env_cfg: &CoordinatorEnvConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
) -> u64 {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    env_cfg
        .force_kill_grace_seconds
        .unwrap_or(cfg.force_kill_grace_seconds)
}

pub async fn monitor_merge_jobs_native(
    repo_root: &Path,
    _env_cfg: &CoordinatorEnvConfig,
    _coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<Option<(String, String)>> {
    let mut blocked_merge: Option<(String, String)> = None;
    loop {
        match state
            .pending_merge_event
            .take()
            .map(Ok)
            .unwrap_or_else(|| state.merge_event_rx.try_recv())
        {
            Ok(evt) => {
                let maybe_job = state.active_merge_jobs.remove(&evt.task_id);
                let elapsed = maybe_job
                    .as_ref()
                    .map(|j| j.started_at.elapsed().as_secs())
                    .unwrap_or(0);
                let mut registry = crate::coordinator::state::coordinator_state_registry_load(
                    repo_root,
                    &BTreeMap::new(),
                )?;
                let now = now_iso_coordinator();
                coordinator_engine::apply_merge_result_in_registry(
                    &mut registry,
                    &evt.task_id,
                    evt.success,
                    &evt.reason,
                    &now,
                )?;
                if evt.success {
                    if let Ok(registry_snapshot) = TaskRegistry::from_value(&registry) {
                        if let Some(task_snapshot) = registry_snapshot.find_task(&evt.task_id) {
                            // Post-merge order is strict:
                            // 1) detach the clean, integrated worker at its current commit
                            // 2) cleanup merged task branch
                            if let Err(error) = switch_worktree_to_base_after_merge(
                                repo_root,
                                task_snapshot,
                                logger,
                            )
                            .await
                            {
                                let message = format!(
                                    "Could not release merged worktree for {}: {error}",
                                    evt.task_id
                                );
                                let _ = append_coordinator_event_with_severity(
                                    repo_root,
                                    EventKind::WorktreeSwitch,
                                    &evt.task_id,
                                    "merge",
                                    "retained",
                                    &message,
                                    "warning",
                                );
                                if let Some(log) = logger {
                                    let _ = log.note(message);
                                }
                            }
                            let branch = task_snapshot.branch().unwrap_or_default();
                            let base = task_snapshot.base_branch("master");
                            if !branch.is_empty() && branch != base {
                                coordinator_runtime::report_branch_cleanup_outcome(
                                    repo_root,
                                    Some(&evt.task_id),
                                    "merge",
                                    branch,
                                    &base,
                                    "merge_success_post_switch",
                                    coordinator_runtime::cleanup_merged_local_branch(
                                        repo_root, branch, &base,
                                    ),
                                    |event_type, task_id, phase, status, message, severity| {
                                        let _ = append_coordinator_event_with_severity(
                                            repo_root, event_type, task_id, phase, status, message,
                                            severity,
                                        );
                                    },
                                    |msg| tracing::warn!("{}", msg),
                                );
                            }
                        }
                    }
                    crate::coordinator::conflict_repair::warn_parked_conflicts(
                        repo_root,
                        &registry,
                        &evt.task_id,
                    );
                    if let Some(log) = logger {
                        let _ = log.note(format!(
                            "- Merge done task={} elapsed={}s",
                            evt.task_id, elapsed
                        ));
                    }
                } else {
                    blocked_merge = Some((evt.task_id.clone(), evt.reason.clone()));
                    if let Some(log) = logger {
                        let _ = log.note(format!(
                            "- Merge failed task={} elapsed={}s reason={}",
                            evt.task_id, elapsed, evt.reason
                        ));
                    }
                }
                recompute_resource_locks_from_tasks(&mut registry);
                set_registry_updated_at(&mut registry);
                crate::coordinator::state::coordinator_state_registry_save(
                    repo_root,
                    &BTreeMap::new(),
                    &registry,
                )?;
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
    while let Some(joined) = state.merge_join_set.try_join_next() {
        let _ = joined;
    }
    Ok(blocked_merge)
}

pub async fn dispatch_ready_tasks_native(
    repo_root: &Path,
    canonical: &crate::config::CanonicalConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    prd_file: &Path,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<usize> {
    let storage_paths = crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(repo_root),
    );
    let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
    if let Ok(Some(ctrl)) = sqlite.get_coordinator_control() {
        if ctrl.mode != "running" && ctrl.mode != "draining" {
            if let Some(log) = logger {
                let _ = log.note(format!(
                    "- Dispatch skipped: coordinator control mode is {}",
                    ctrl.mode
                ));
            }
            return Ok(0);
        }
    }

    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    ensure_performer_ipc_listener(repo_root, state, logger).await?;
    state
        .dispatch_retry_not_before
        .retain(|_, until| *until > Instant::now());
    let max_dispatch_total = env_cfg.max_dispatch.unwrap_or(cfg.max_dispatch);
    let max_parallel = env_cfg.max_parallel.unwrap_or(cfg.max_parallel);

    // RL-THROTTLE-006: lazy-initialize effective/original concurrency.
    if state.original_max_parallel == 0 {
        state.original_max_parallel = max_parallel;
        state.effective_max_parallel = max_parallel;
    }
    if dispatch_limit_reached(repo_root, state, max_dispatch_total, logger) {
        return Ok(0);
    }
    let remaining_budget = if max_dispatch_total == 0 {
        usize::MAX
    } else {
        max_dispatch_total.saturating_sub(state.dispatched_total_run)
    };
    run_dispatch_pipeline(
        DispatchPipelineContext {
            repo_root,
            canonical,
            coordinator,
            env_cfg,
            prd_file,
            state,
            logger,
            cfg: &cfg,
        },
        remaining_budget,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        maybe_rollback_new_worktree_on_sanitize_failure, merge_gate_check, prepare_clean_worktree,
        record_dispatch_retry_or_block, refresh_task_active_session_id_in_registry,
        select_dispatch_candidate, should_emit_priority_zero_dispatch_skip,
        sync_registry_from_prd_native, MergeGateResult, SanitizeOptions,
    };
    use crate::coordinator::control_plane::sanitize::RollbackWorktreeOptions;
    use crate::coordinator::model::{ExternalBlockSource, ExternalTaskBlock, Task, TaskRegistry};
    use crate::coordinator::runtime::CoordinatorRunState;
    use rusqlite::Connection;
    use serde_json::json;
    use std::collections::{BTreeMap, HashMap};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::{fs, time::SystemTime};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn run_git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn make_test_repo() -> PathBuf {
        let suffix = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let repo = std::env::temp_dir().join(format!(
            "macc-control-plane-tests-{}-{}-{}",
            std::process::id(),
            nanos,
            suffix
        ));
        fs::create_dir_all(&repo).expect("create temp repo");
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "tests@example.com"]);
        run_git(&repo, &["config", "user.name", "MACC Tests"]);
        fs::write(repo.join("base.txt"), "base\n").expect("write base");
        run_git(&repo, &["add", "base.txt"]);
        run_git(&repo, &["commit", "-m", "base"]);
        repo
    }

    fn run_async_test<F>(future: F) -> F::Output
    where
        F: Future,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create tokio runtime")
            .block_on(future)
    }

    fn create_pool_worktree(repo: &Path) -> PathBuf {
        let mut created = crate::create_worktrees(
            repo,
            &crate::WorktreeCreateSpec {
                slug: "worker".to_string(),
                tool: "codex".to_string(),
                count: 1,
                base: "main".to_string(),
                dir: PathBuf::from(".macc/worktree"),
                scope: None,
                feature: None,
            },
        )
        .expect("create worktree");
        created.pop().expect("one worktree created").path
    }

    #[test]
    fn prd_sync_replaces_the_contract_while_preserving_retained_work() {
        use crate::coordinator::state::{
            coordinator_state_registry_load, coordinator_state_registry_save,
        };
        let repo = make_test_repo();
        let prd = repo.join("prd.json");
        let load = || {
            let value = coordinator_state_registry_load(&repo, &BTreeMap::new()).unwrap();
            TaskRegistry::from_value(&value).unwrap().tasks.remove(0)
        };
        let sync = |definition: serde_json::Value| {
            fs::write(&prd, json!({"tasks":[definition]}).to_string()).unwrap();
            sync_registry_from_prd_native(&repo, &prd, None).unwrap();
            load()
        };
        let minimal = json!({"id":"TASK-1","title":"Work"});
        let mut retained = sync(minimal.clone());
        retained.state = "blocked".into();
        retained.tool = Some("worker-tool".into());
        retained.assignee = Some(json!("worker-01"));
        retained.worktree = Some(
            serde_json::from_value(json!({
                "worktree_path":"worker-01","branch":"task/one","last_commit":"abc",
                "session_id":"session-1","custom":"worker metadata"
            }))
            .unwrap(),
        );
        retained.review =
            Some(serde_json::from_value(json!({"reason":"Changes requested"})).unwrap());
        let rt = retained.ensure_runtime();
        rt.claim_id = Some("claim-1".into());
        rt.attempt = Some(3);
        rt.retries = Some(2);
        rt.review_cycles = Some(1);
        rt.current_phase = Some("fix".into());
        rt.extra.insert("custom".into(), json!({"checkpoint":1}));
        coordinator_state_registry_save(&repo, &BTreeMap::new(), &json!({"tasks":[retained]}))
            .unwrap();
        let before = load();

        let mut contract = json!({
            "id":"TASK-1","title":"Work","description":"text","steps":["first"],
            "acceptance_criteria":["criterion"],"change_scope":{"write":["src/**"]},
            "tests":["unit"],"custom":{"obsolete":1},"scope":"library",
            "exclusive_resources":["build"]
        });
        let added = sync(contract.clone());
        assert_eq!(added.extra["custom"], json!({"obsolete":1}));
        assert_eq!(added.extra["tests"], json!(["unit"]));
        assert_eq!(added.scope.as_deref(), Some("library"));
        contract["custom"] = json!({"updated":2});
        contract["tests"] = json!(["integration"]);
        contract["scope"] = json!("service");
        let changed = sync(contract);
        assert_eq!(changed.extra["custom"], json!({"updated":2}));
        assert_eq!(changed.extra["tests"], json!(["integration"]));
        assert_eq!(changed.scope.as_deref(), Some("service"));

        let removed = sync(minimal.clone());
        assert!(removed.extra.is_empty(), "{:?}", removed.extra);
        assert!(removed.scope.is_none() && removed.exclusive_resources.is_empty());
        for task in [&added, &changed, &removed] {
            assert_eq!(task.state, "blocked");
            assert_eq!(task.tool, before.tool);
            assert_eq!(task.assignee, before.assignee);
            assert_eq!(task.worktree, before.worktree);
            assert_eq!(task.review, before.review);
            assert_eq!(task.task_runtime, before.task_runtime);
        }
        assert_eq!(sync(minimal), removed);
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn prd_sync_preserves_operator_declared_external_block() {
        let repo = make_test_repo();
        let mut task = Task {
            id: "TASK-1".to_string(),
            state: "todo".to_string(),
            blocked_on_external: Some(ExternalTaskBlock {
                reason: "Waiting for operator evidence".to_string(),
                clears_when: "The operator records approval".to_string(),
                tracking_id: Some("OPS-1".to_string()),
                source: ExternalBlockSource::Operator,
            }),
            ..Task::default()
        };
        task.ensure_runtime();
        let registry = TaskRegistry {
            tasks: vec![task],
            ..TaskRegistry::default()
        };
        crate::coordinator::state::coordinator_state_registry_save(
            &repo,
            &BTreeMap::new(),
            &registry.to_value().unwrap(),
        )
        .unwrap();
        let prd_path = repo.join("prd.json");
        fs::write(
            &prd_path,
            serde_json::to_vec(&json!({"tasks": [{"id": "TASK-1"}]})).unwrap(),
        )
        .unwrap();

        sync_registry_from_prd_native(&repo, &prd_path, None).unwrap();

        let stored =
            crate::coordinator::state::coordinator_state_registry_load(&repo, &BTreeMap::new())
                .unwrap();
        let registry = TaskRegistry::from_value(&stored).unwrap();
        let task = registry.find_task("TASK-1").unwrap();
        assert_eq!(
            task.workflow_state(),
            Some(crate::coordinator::WorkflowState::Blocked)
        );
        assert_eq!(
            task.blocked_on_external.as_ref().map(|block| block.source),
            Some(ExternalBlockSource::Operator)
        );

        let _ = fs::remove_dir_all(repo);
    }

    fn has_worktree_orphan_cleaned_event(
        repo: &Path,
        expected_path: &Path,
        expected_step: &str,
    ) -> bool {
        let db_path = repo.join(".macc").join("state").join("coordinator.sqlite");
        if !db_path.exists() {
            return false;
        }
        let Ok(conn) = Connection::open(db_path) else {
            return false;
        };
        let mut stmt = conn
            .prepare(
                "SELECT payload_json FROM events WHERE event_type = 'worktree_orphan_cleaned' ORDER BY seq DESC LIMIT 1",
            )
            .expect("prepare query");
        let mut rows = stmt.query([]).expect("query events");
        let Some(row) = rows.next().expect("iterate rows") else {
            return false;
        };
        let payload_raw: String = row.get(0).expect("payload json");
        let Ok(payload_json) = serde_json::from_str::<serde_json::Value>(&payload_raw) else {
            return false;
        };
        payload_json["worktree_path"]
            .as_str()
            .map(|value| value == expected_path.to_string_lossy())
            .unwrap_or(false)
            && payload_json["sanitize_step"]
                .as_str()
                .map(|value| value == expected_step)
                .unwrap_or(false)
    }

    fn has_dispatch_retry_limit_event(repo: &Path, task_id: &str) -> bool {
        let db_path = repo.join(".macc").join("state").join("coordinator.sqlite");
        if !db_path.exists() {
            return false;
        }
        let Ok(conn) = Connection::open(db_path) else {
            return false;
        };
        let mut stmt = conn
            .prepare(
                "SELECT task_id FROM events WHERE event_type = 'dispatch_retry_limit_reached' AND task_id = ?1 ORDER BY seq DESC LIMIT 1",
            )
            .expect("prepare query");
        let mut rows = stmt.query([task_id]).expect("query events");
        let Some(row) = rows.next().expect("iterate rows") else {
            return false;
        };
        let event_task_id: String = row.get(0).expect("task_id");
        event_task_id == task_id
    }

    #[test]
    fn plan_usage_limit_is_tool_unavailability_not_a_task_failure() {
        // Verbatim shape of a provider review failure that previously blocked a
        // task with E901 instead of throttling the tool.
        let reason = "phase 'review' failed for task T on attempt 1/1: status=exit status: 1 stdout=\"\" stderr=\"{\"type\":\"error\",\"message\":\"You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Dec 13th, 2026 1:50 AM.\"}\"";
        assert!(super::is_tool_unavailability_error(reason));
        assert!(super::is_tool_unavailability_error(
            "ERROR: You have reached your usage limit."
        ));
        assert!(!super::is_tool_unavailability_error(
            "phase 'review' failed: assertion failed in usage_limits_test.rs"
        ));
    }

    #[test]
    fn priority_zero_dispatch_skip_logs_only_once_for_same_task() {
        let mut state = CoordinatorRunState::new();
        assert!(should_emit_priority_zero_dispatch_skip(
            &mut state, "TASK-1"
        ));
        assert!(!should_emit_priority_zero_dispatch_skip(
            &mut state, "TASK-1"
        ));
        assert!(should_emit_priority_zero_dispatch_skip(
            &mut state, "TASK-2"
        ));
    }

    fn retry_gate(repo: &Path, id: &str, branch: Option<&str>) -> MergeGateResult {
        let task: Task =
            serde_json::from_value(json!({"id":id,"worktree":{"branch":branch}})).unwrap();
        merge_gate_check(&task, "main", repo).unwrap()
    }

    #[test]
    fn merge_gate_check_returns_no_branch_when_task_branch_missing() {
        let repo = make_test_repo();
        assert_eq!(
            retry_gate(&repo, "TASK-MISSING-001", None),
            MergeGateResult::NoBranchProceed
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn merge_gate_retains_clean_but_unreviewed_branch() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "task/task-merge-001"]);
        fs::write(repo.join("task.txt"), "task work\n").expect("write task file");
        run_git(&repo, &["add", "task.txt"]);
        run_git(&repo, &["commit", "-m", "task commit"]);
        run_git(&repo, &["checkout", "main"]);

        assert_eq!(
            retry_gate(&repo, "TASK-MERGE-001", Some("task/task-merge-001")),
            MergeGateResult::Retained
        );
        let output = Command::new("git")
            .args(["log", "--oneline", "main", "--", "task.txt"])
            .current_dir(&repo)
            .output()
            .expect("git log");
        assert!(
            output.status.success(),
            "git log failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).trim().is_empty(),
            "unverified retry commit reached main"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn retry_requires_the_assigned_tip_and_its_task_proof_on_base() {
        let repo = make_test_repo();
        let worker = tempfile::tempdir().unwrap();
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "task/t-1",
                worker.path().to_str().unwrap(),
                "main",
            ],
        );
        run_git(
            worker.path(),
            &["commit", "--allow-empty", "-m", "[macc:task T-1]"],
        );
        let sha = crate::git::head_commit(worker.path()).unwrap();
        run_git(&repo, &["branch", "task/t-10", "main"]);
        run_git(&repo, &["checkout", "task/t-10"]);
        run_git(
            &repo,
            &["commit", "--allow-empty", "-m", "[macc:task T-10]"],
        );
        run_git(&repo, &["checkout", "main"]);
        assert!(crate::git::list_branches_by_prefix(&repo, "task/t-1")
            .unwrap()
            .contains(&"task/t-1".to_owned()));
        let before = crate::git::head_commit(&repo).unwrap();
        let mut task: Task = serde_json::from_value(json!({"id":"T-1","worktree":{"branch":"task/t-1"},"task_runtime":{"completion_commit_sha":sha}})).unwrap();
        assert_eq!(
            merge_gate_check(&task, "main", &repo).unwrap(),
            MergeGateResult::Retained
        );
        assert_eq!(crate::git::head_commit(&repo).unwrap(), before);
        run_git(&repo, &["merge", "--ff-only", "task/t-1"]);
        assert_eq!(
            merge_gate_check(&task, "main", &repo).unwrap(),
            MergeGateResult::Merged
        );
        task.id = "T-10".into();
        assert_eq!(
            merge_gate_check(&task, "main", &repo).unwrap(),
            MergeGateResult::Retained
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn merge_gate_check_salvages_work_while_the_operator_has_uncommitted_changes() {
        // The gate used to check branches out in the repo root, so any dirty
        // working tree turned every salvageable task into a conflict.
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "task/task-dirty-001"]);
        fs::write(repo.join("task.txt"), "task work\n").expect("write task file");
        run_git(&repo, &["add", "task.txt"]);
        run_git(&repo, &["commit", "-m", "task commit"]);
        run_git(&repo, &["checkout", "main"]);
        // Operator leaves WIP on an unrelated file.
        fs::write(repo.join("base.txt"), "operator wip\n").expect("write wip");

        assert_eq!(
            retry_gate(&repo, "TASK-DIRTY-001", Some("task/task-dirty-001")),
            MergeGateResult::Retained
        );
        assert_eq!(
            fs::read_to_string(repo.join("base.txt")).expect("read"),
            "operator wip\n",
            "operator WIP must be preserved by the merge gate"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn merge_gate_check_does_not_move_the_operators_branch() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "task/task-branch-001"]);
        fs::write(repo.join("task.txt"), "task work\n").expect("write task file");
        run_git(&repo, &["add", "task.txt"]);
        run_git(&repo, &["commit", "-m", "task commit"]);
        run_git(&repo, &["checkout", "main"]);
        run_git(&repo, &["checkout", "-b", "operator/wip"]);

        assert_eq!(
            retry_gate(&repo, "TASK-BRANCH-001", Some("task/task-branch-001")),
            MergeGateResult::Retained
        );
        let head = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&repo)
            .output()
            .expect("git rev-parse");
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "operator/wip",
            "merge gate must not move the operator's HEAD"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn merge_gate_check_returns_conflict_on_conflicting_retry_branch() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "task/task-conflict-001"]);
        fs::write(repo.join("base.txt"), "task-side\n").expect("write task-side change");
        run_git(&repo, &["add", "base.txt"]);
        run_git(&repo, &["commit", "-m", "task conflicting commit"]);
        run_git(&repo, &["checkout", "main"]);
        fs::write(repo.join("base.txt"), "main-side\n").expect("write main-side change");
        run_git(&repo, &["add", "base.txt"]);
        run_git(&repo, &["commit", "-m", "main conflicting commit"]);

        assert_eq!(
            retry_gate(&repo, "TASK-CONFLICT-001", Some("task/task-conflict-001")),
            MergeGateResult::Retained
        );
        let status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&repo)
            .output()
            .expect("git status");
        assert!(
            status.status.success(),
            "git status failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "merge gate should abort conflict and leave clean tree"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn refresh_task_active_session_id_updates_runtime_from_state_file() {
        let repo = make_test_repo();
        let worktree = repo.join(".macc/worktree/worker-01");
        fs::create_dir_all(&worktree).expect("create worktree directory");
        let state_dir = repo.join(".macc/state");
        fs::create_dir_all(&state_dir).expect("create state directory");

        fs::create_dir_all(worktree.join(".macc")).unwrap();
        let spec = serde_json::json!({"id":"codex", "performer":{"session":{
            "enabled":true, "scope":"task_role_tool"}}});
        fs::write(worktree.join(".macc/tool.json"), spec.to_string()).unwrap();
        let identity = crate::coordinator::session_identity::identity(
            &repo,
            &worktree,
            "L4-SES-002",
            "performer",
            "codex",
            &spec,
            &crate::coordinator::session_identity::SessionRouting::from_environment(),
        )
        .unwrap();
        let state_payload = serde_json::json!({
            "tools": {
                "codex": {
                    "sessions": {
                        "codex-session-new": {
                            "session_identity": identity,
                            "status": "available",
                            "created_at": "2026-04-01T00:00:00Z",
                            "updated_at": chrono::Utc::now().to_rfc3339()
                        }
                    }
                }
            }
        });
        fs::write(
            state_dir.join("tool-sessions.json"),
            serde_json::to_string_pretty(&state_payload).expect("serialize state payload"),
        )
        .expect("write tool-sessions.json");

        let mut registry = serde_json::json!({
            "tasks": [{
                "id": "L4-SES-002",
                "state": "claimed",
                "task_runtime": {
                    "active_session_id": "codex-session-old",
                    "last_session_id": "codex-session-old",
                    "last_session_tool": "codex"
                }
            }]
        });
        let refreshed = refresh_task_active_session_id_in_registry(
            &mut registry,
            &repo,
            "L4-SES-002",
            "codex",
            &worktree,
        )
        .expect("refresh session id");
        assert_eq!(refreshed.as_deref(), Some("codex-session-new"));
        assert_eq!(
            registry["tasks"][0]["task_runtime"]["active_session_id"],
            "codex-session-new"
        );
        assert_eq!(
            registry["tasks"][0]["task_runtime"]["last_session_id"],
            "codex-session-new"
        );
        assert_eq!(
            registry["tasks"][0]["task_runtime"]["last_session_tool"],
            "codex"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn integrity_pause_uses_detached_head_and_reports_the_actual_runner_cause() {
        use crate::coordinator::helpers::integrity_pause_reason;
        let root = make_test_repo();
        run_git(&root, &["checkout", "--detach"]);
        let check = |base, code| integrity_pause_reason(&root, base, code, "Session lease expired");
        assert!(check("main", Some("E901")).is_none());
        run_git(&root, &["commit", "--allow-empty", "-qm", "pending work"]);
        let reason = check("main", Some("E901")).unwrap();
        assert!(reason.contains("Session lease expired"));
        assert!(reason.contains("1 unmerged commit"));
        assert!(check("unavailable-base", Some("E901"))
            .unwrap()
            .contains("could not verify"));
        assert!(check("main", Some("E101")).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn released_worker_survives_registry_rotation() {
        let root = make_test_repo();
        fs::write(root.join(".gitignore"), ".macc/\n").unwrap();
        run_git(&root, &["add", ".gitignore"]);
        run_git(&root, &["commit", "-qm", "ignore MACC runtime"]);
        let worker = crate::create_worktrees(
            &root,
            &crate::WorktreeCreateSpec {
                slug: "worker-01".into(),
                tool: "fixture".into(),
                count: 1,
                base: "main".into(),
                dir: ".macc/worktree".into(),
                scope: None,
                feature: None,
            },
        )
        .unwrap()
        .pop()
        .unwrap();
        let task: Task = serde_json::from_value(json!({"id":"A","state":"merged","worktree":{
            "worktree_path":worker.path,"branch":worker.branch,"base_branch":"main"
        }}))
        .unwrap();
        run_async_test(super::switch_worktree_to_base_after_merge(
            &root, &task, None,
        ))
        .unwrap();
        let (selected, _) = crate::coordinator::helpers::find_reusable_worktree_native(
            &root,
            &json!({"tasks":[]}),
            "fixture",
            "main",
            0,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(selected.unwrap().0, worker.path);
        assert!(crate::read_worktree_metadata(&worker.path)
            .unwrap()
            .unwrap()
            .released_head
            .is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_clean_worktree_skips_fetch_when_origin_missing() {
        let repo = make_test_repo();
        let result = run_async_test(prepare_clean_worktree(
            &repo,
            "main",
            SanitizeOptions {
                fetch_remote: true,
                fail_on_fetch_error: false,
                tag_abandoned: false,
            },
        ))
        .expect("prepare clean worktree succeeds");
        assert_eq!(result, None);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn prepare_clean_worktree_continues_when_origin_fetch_fails() {
        let repo = make_test_repo();
        run_git(
            &repo,
            &["remote", "add", "origin", "/tmp/macc-missing-origin-repo"],
        );
        let result = run_async_test(prepare_clean_worktree(
            &repo,
            "main",
            SanitizeOptions {
                fetch_remote: true,
                fail_on_fetch_error: false,
                tag_abandoned: false,
            },
        ))
        .expect("prepare clean worktree should continue after fetch failure");
        assert_eq!(result, None);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn prepare_clean_worktree_still_fails_when_reset_to_base_fails() {
        let repo = make_test_repo();
        run_git(
            &repo,
            &["remote", "add", "origin", "/tmp/macc-missing-origin-repo"],
        );
        let result = run_async_test(prepare_clean_worktree(
            &repo,
            "missing-base-branch",
            SanitizeOptions {
                fetch_remote: true,
                fail_on_fetch_error: false,
                tag_abandoned: false,
            },
        ))
        .expect("prepare clean worktree call should not error");
        assert_eq!(result, Some("reset_hard_base_branch"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn sanitize_failure_rolls_back_new_worktree_and_emits_event() {
        let repo = make_test_repo();
        let worktree_path = create_pool_worktree(&repo);
        assert!(worktree_path.exists());

        let mut state = CoordinatorRunState::new();
        state.last_session_activity_at.insert(
            worktree_path.to_string_lossy().to_string(),
            chrono::Utc::now().timestamp(),
        );

        let rolled_back = maybe_rollback_new_worktree_on_sanitize_failure(
            &repo,
            &mut state,
            "L5-CTRL-002",
            "reset_hard_base_branch",
            RollbackWorktreeOptions {
                path: Some(&worktree_path),
                was_newly_created: true,
                enabled: true,
            },
            None,
        );

        assert!(rolled_back);
        assert!(!worktree_path.exists());
        assert!(!state
            .last_session_activity_at
            .contains_key(&worktree_path.to_string_lossy().to_string()));
        assert!(has_worktree_orphan_cleaned_event(
            &repo,
            &worktree_path,
            "reset_hard_base_branch"
        ));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn sanitize_failure_rollback_disabled_keeps_new_worktree() {
        let repo = make_test_repo();
        let worktree_path = create_pool_worktree(&repo);
        assert!(worktree_path.exists());

        let mut state = CoordinatorRunState::new();
        state.last_session_activity_at.insert(
            worktree_path.to_string_lossy().to_string(),
            chrono::Utc::now().timestamp(),
        );

        let rolled_back = maybe_rollback_new_worktree_on_sanitize_failure(
            &repo,
            &mut state,
            "L5-CTRL-002",
            "reset_hard_base_branch",
            RollbackWorktreeOptions {
                path: Some(&worktree_path),
                was_newly_created: true,
                enabled: false,
            },
            None,
        );

        assert!(!rolled_back);
        assert!(worktree_path.exists());
        assert!(state
            .last_session_activity_at
            .contains_key(&worktree_path.to_string_lossy().to_string()));
        assert!(!has_worktree_orphan_cleaned_event(
            &repo,
            &worktree_path,
            "reset_hard_base_branch"
        ));
        let _ = crate::remove_worktree(&repo, &worktree_path, true);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn sanitize_failure_on_reused_worktree_does_not_rollback() {
        let repo = make_test_repo();
        let worktree_path = create_pool_worktree(&repo);
        assert!(worktree_path.exists());

        let mut state = CoordinatorRunState::new();
        state.last_session_activity_at.insert(
            worktree_path.to_string_lossy().to_string(),
            chrono::Utc::now().timestamp(),
        );

        let rolled_back = maybe_rollback_new_worktree_on_sanitize_failure(
            &repo,
            &mut state,
            "L5-CTRL-002",
            "reset_hard_base_branch",
            RollbackWorktreeOptions {
                path: Some(&worktree_path),
                was_newly_created: false,
                enabled: true,
            },
            None,
        );

        assert!(!rolled_back);
        assert!(worktree_path.exists());
        assert!(state
            .last_session_activity_at
            .contains_key(&worktree_path.to_string_lossy().to_string()));
        assert!(!has_worktree_orphan_cleaned_event(
            &repo,
            &worktree_path,
            "reset_hard_base_branch"
        ));
        let _ = crate::remove_worktree(&repo, &worktree_path, true);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn dispatch_retry_limit_blocks_task_and_emits_event() {
        let repo = make_test_repo();
        crate::init(&crate::ProjectPaths::from_root(&repo), false).expect("init repo");
        crate::coordinator::state::coordinator_state_registry_save(
            &repo,
            &BTreeMap::new(),
            &json!({
                "tasks": [{
                    "id": "L5-CTRL-004",
                    "state": "todo",
                    "task_runtime": {}
                }]
            }),
        )
        .expect("seed registry");

        let mut state = CoordinatorRunState::new();
        for _ in 0..4 {
            let blocked =
                record_dispatch_retry_or_block(&repo, &mut state, "L5-CTRL-004", 2, 5, None)
                    .expect("record retry");
            assert!(!blocked);
        }
        let blocked = record_dispatch_retry_or_block(&repo, &mut state, "L5-CTRL-004", 2, 5, None)
            .expect("record retry");
        assert!(blocked);
        assert!(!state.dispatch_retry_count.contains_key("L5-CTRL-004"));
        assert!(!state.dispatch_retry_not_before.contains_key("L5-CTRL-004"));

        let registry =
            crate::coordinator::state::coordinator_state_registry_load(&repo, &BTreeMap::new())
                .expect("load registry");
        let registry = TaskRegistry::from_value(&registry).expect("typed registry");
        let task = registry.find_task("L5-CTRL-004").expect("task exists");
        assert_eq!(task.state, "blocked");
        assert_eq!(
            task.task_runtime.last_error.as_deref(),
            Some("dispatch_retry_limit_exceeded")
        );
        assert!(has_dispatch_retry_limit_event(&repo, "L5-CTRL-004"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn manual_unlock_resets_dispatch_retry_count_for_future_dispatch() {
        let repo = make_test_repo();
        crate::init(&crate::ProjectPaths::from_root(&repo), false).expect("init repo");
        crate::coordinator::state::coordinator_state_registry_save(
            &repo,
            &BTreeMap::new(),
            &json!({
                "tasks": [{
                    "id": "L5-CTRL-004",
                    "state": "todo",
                    "task_runtime": {}
                }]
            }),
        )
        .expect("seed registry");

        let mut state = CoordinatorRunState::new();
        for _ in 0..5 {
            let _ = record_dispatch_retry_or_block(&repo, &mut state, "L5-CTRL-004", 2, 5, None)
                .expect("record retry");
        }

        let mut args = BTreeMap::new();
        args.insert("task-id".to_string(), "L5-CTRL-004".to_string());
        args.insert("state".to_string(), "todo".to_string());
        args.insert("reason".to_string(), "manual_unlock".to_string());
        crate::coordinator::state::coordinator_state_apply_transition(&repo, &args)
            .expect("manual unlock transition");

        let blocked = record_dispatch_retry_or_block(&repo, &mut state, "L5-CTRL-004", 2, 5, None)
            .expect("record retry after unlock");
        assert!(!blocked);
        assert_eq!(state.dispatch_retry_count.get("L5-CTRL-004"), Some(&1));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn select_dispatch_candidate_prefers_highest_priority_ready_task() {
        let registry = json!({
            "tasks": [
                {
                    "id": "T-LOW",
                    "title": "lower priority",
                    "state": "todo",
                    "priority": "5",
                    "dependencies": [],
                    "exclusive_resources": []
                },
                {
                    "id": "T-HIGH",
                    "title": "higher priority",
                    "state": "todo",
                    "priority": "1",
                    "dependencies": [],
                    "exclusive_resources": []
                }
            ],
            "resource_locks": {}
        });
        let cfg = crate::coordinator::task_selector::TaskSelectorConfig {
            quota_keys: Default::default(),
            enabled_tools: vec!["codex".to_string()],
            tool_priority: vec!["codex".to_string()],
            max_parallel_per_tool: HashMap::new(),
            tool_specializations: HashMap::new(),
            max_parallel: 2,
            default_tool: "codex".to_string(),
            default_base_branch: "main".to_string(),
            now: chrono::Utc::now().to_rfc3339(),
            throttle_registry: BTreeMap::new(),
            rate_limit_fallback_enabled: false,
            external_merged_ids: std::collections::HashSet::new(),
            max_same_worktree_retries: 1,
        };
        let candidate = select_dispatch_candidate(&registry, &cfg).expect("candidate selected");
        assert_eq!(candidate.task.id, "T-HIGH");
    }

    #[test]
    fn test_consume_runtime_events_replays_properly() {
        let repo = make_test_repo();
        let project_paths = crate::ProjectPaths::from_root(&repo);
        let storage_paths =
            crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&project_paths);
        let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
        let conn = sqlite.open().unwrap();
        sqlite.init_schema(&conn).unwrap();

        let e1 = crate::coordinator::CoordinatorEventRecord {
            schema_version: "1".to_string(),
            event_id: "evt-1".to_string(),
            run_id: Some("run-1".to_string()),
            coordinator_epoch: Some(1),
            claim_id: Some("claim-1".to_string()),
            seq: 10,
            ts: "2026-03-20T12:00:00Z".to_string(),
            source: "performer".to_string(),
            task_id: Some("T1".to_string()),
            event_type: "heartbeat".to_string(),
            phase: Some("dev".to_string()),
            status: "ok".to_string(),
            ..Default::default()
        };
        let e2 = crate::coordinator::CoordinatorEventRecord {
            schema_version: "1".to_string(),
            event_id: "evt-2".to_string(),
            run_id: Some("run-1".to_string()),
            coordinator_epoch: Some(1),
            claim_id: Some("claim-1".to_string()),
            seq: 20,
            ts: "2026-03-20T12:05:00Z".to_string(),
            source: "performer".to_string(),
            task_id: Some("T1".to_string()),
            event_type: "heartbeat".to_string(),
            phase: Some("dev".to_string()),
            status: "ok".to_string(),
            ..Default::default()
        };

        sqlite.append_event_record(&e1).unwrap();
        sqlite.append_event_record(&e2).unwrap();

        let mut run_state = CoordinatorRunState::new();

        // evt-2 superseded evt-1: only the last heartbeat of a task is stored.
        let replayed = super::consume_runtime_events(&repo, &mut run_state, None).unwrap();
        assert_eq!(replayed, 1);

        // A stop before registry application must replay the same event on restart.
        let mut run_state = CoordinatorRunState::new();
        assert_eq!(
            super::consume_runtime_events(&repo, &mut run_state, None).unwrap(),
            1
        );
        super::apply_runtime_event_bus_updates(
            &repo,
            &Default::default(),
            None,
            &mut run_state,
            None,
        )
        .unwrap();
        let last_event_id: String = conn
            .query_row(
                "SELECT last_event_id FROM event_cursor WHERE stream = 'coordinator'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_event_id, "evt-2");

        let replayed_again = super::consume_runtime_events(&repo, &mut run_state, None).unwrap();
        assert_eq!(replayed_again, 0);

        let e3 = crate::coordinator::CoordinatorEventRecord {
            schema_version: "1".to_string(),
            event_id: "evt-3".to_string(),
            run_id: Some("run-1".to_string()),
            coordinator_epoch: Some(1),
            claim_id: Some("claim-1".to_string()),
            seq: 1,
            ts: "2026-03-20T12:10:00Z".to_string(),
            source: "performer".to_string(),
            task_id: Some("T1".to_string()),
            event_type: "heartbeat".to_string(),
            phase: Some("dev".to_string()),
            status: "ok".to_string(),
            ..Default::default()
        };
        sqlite.append_event_record(&e3).unwrap();

        let replayed_third = super::consume_runtime_events(&repo, &mut run_state, None).unwrap();
        assert_eq!(replayed_third, 1);
        super::apply_runtime_event_bus_updates(
            &repo,
            &Default::default(),
            None,
            &mut run_state,
            None,
        )
        .unwrap();

        let last_event_id: String = conn
            .query_row(
                "SELECT last_event_id FROM event_cursor WHERE stream = 'coordinator'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_event_id, "evt-3");

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn test_check_and_emit_skipped_phases() {
        let repo = make_test_repo();
        let project_paths = crate::ProjectPaths::from_root(&repo);
        let storage_paths =
            crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&project_paths);
        let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths.clone());
        let conn = sqlite.open().unwrap();
        sqlite.init_schema(&conn).unwrap();

        // 1. Create a task that has finished dev phase (InProgress workflow state)
        let mut task = Task {
            id: "T-SKIP-1".to_string(),
            state: "in_progress".to_string(),
            ..Default::default()
        };

        // 2. Set phase config to have testing disabled and review enabled
        let phases = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };

        // 3. Call check_and_emit_skipped_phases
        let changed = super::check_and_emit_skipped_phases(&repo, &mut task, &phases).unwrap();
        assert!(changed);

        // 4. Assert that "test_skipped_emitted" is now true in runtime extra
        let runtime = task.ensure_runtime();
        assert_eq!(
            runtime.extra.get("test_skipped_emitted").unwrap().as_bool(),
            Some(true)
        );

        // 5. Calling it again should return changed = false (idempotence)
        let changed_again =
            super::check_and_emit_skipped_phases(&repo, &mut task, &phases).unwrap();
        assert!(!changed_again);

        // 6. Verify the event actually got appended to SQLite storage
        let mut stmt = conn.prepare("SELECT event_type, phase, status, payload_json FROM events WHERE task_id = 'T-SKIP-1'").unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        let event_type: String = row.get(0).unwrap();
        let phase: Option<String> = row.get(1).unwrap();
        let status: String = row.get(2).unwrap();
        let payload_json: String = row.get(3).unwrap();

        assert_eq!(event_type, "phase_skipped");
        assert_eq!(phase, Some("test".to_string()));
        assert_eq!(status, "skipped");
        assert!(payload_json.contains("testing skipped by config"));

        let _ = fs::remove_dir_all(repo);
    }
}
