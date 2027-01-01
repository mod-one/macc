mod failure;
mod launch;
mod prepare;
pub(crate) use prepare::retry_apply;
#[cfg(test)]
mod tests;
use super::base::{
    mark_task_merged_from_merge_gate, resolve_rate_limit_fallback_enabled, retry_count_for_task,
    CoordinatorLog,
};
use super::merge_gate::{merge_gate_check, MergeGateResult};
use super::phase_runner::{
    append_task_lifecycle_event_with_session, ensure_tool_json_for_tool, read_session_id_from_state,
};
use super::sanitize::{
    maybe_rollback_new_worktree_on_sanitize_failure, sanitize_worktree_to_base,
    RollbackWorktreeOptions,
};
use crate::config::CoordinatorConfigResolved;
use crate::coordinator::helpers::{
    append_coordinator_event_with_severity, find_reusable_worktree_for_task,
    is_worktree_activity_recent, now_iso_coordinator, recompute_resource_locks_from_tasks,
    score_worktree_session_warmth, set_registry_updated_at,
};
use crate::coordinator::runtime::{CoordinatorJob, CoordinatorRunState};
use crate::coordinator::types::CoordinatorEnvConfig;
use crate::coordinator::EventKind;
use crate::coordinator::{engine as coordinator_engine, runtime as coordinator_runtime};
use crate::{MaccError, Result};
use launch::launch_performer;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

fn ensure_expected_worktree_branch(worktree_path: &Path, expected_branch: &str) -> Result<bool> {
    let current_branch = crate::git::current_branch(worktree_path)?;
    Ok(current_branch == expected_branch)
}
pub(super) struct DispatchCandidate {
    pub(super) task: crate::coordinator::task_selector::SelectedTask,
    worktree_slot: WorktreeSlot,
}

#[derive(Debug, Clone)]
enum WorktreeSlot {
    Auto,
}

#[derive(Debug, Clone)]
pub(super) struct AcquiredWorktree {
    path: PathBuf,
    branch: String,
    last_commit: String,
    active_session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct DispatchClaim {
    task_id: String,
    worktree_path: PathBuf,
    branch: String,
    tool: String,
    base_branch: String,
    active_session_id: Option<String>,
    claim_id: String,
    /// Non-zero when this dispatch resumes a task that was parked after
    /// reporting `error_with_changes`. Surfaced to the performer so the prompt
    /// describes the already-committed work instead of asking the tool to start
    /// the task over on top of it.
    resume_attempt: usize,
}

pub(super) struct LaunchPerformerContext<'a> {
    pub(super) repo_root: &'a Path,
    pub(super) prd_file: &'a Path,
    pub(super) canonical: &'a crate::config::CanonicalConfig,
    pub(super) coordinator: Option<&'a crate::config::CoordinatorConfig>,
    pub(super) env_cfg: &'a CoordinatorEnvConfig,
    pub(super) state: &'a mut CoordinatorRunState,
    pub(super) logger: Option<&'a dyn CoordinatorLog>,
}

pub(super) struct DispatchPipelineContext<'a> {
    pub(super) repo_root: &'a Path,
    pub(super) canonical: &'a crate::config::CanonicalConfig,
    pub(super) coordinator: Option<&'a crate::config::CoordinatorConfig>,
    pub(super) env_cfg: &'a CoordinatorEnvConfig,
    pub(super) prd_file: &'a Path,
    pub(super) state: &'a mut CoordinatorRunState,
    pub(super) logger: Option<&'a dyn CoordinatorLog>,
    pub(super) cfg: &'a CoordinatorConfigResolved,
}

/// A diagnostic can still explain local waits without Git. Dispatch must
/// propagate the error rather than use an unavailable branch as evidence.
fn refresh_selection(
    root: &Path,
    selector: &mut crate::coordinator::task_selector::TaskSelectorConfig,
    registry: &mut crate::coordinator::model::TaskRegistry,
) -> Result<()> {
    crate::coordinator::commit_reconciler::refresh_dependency_evidence(
        root,
        &selector.default_base_branch,
        registry,
    )?;
    selector.external_merged_ids = registry.external_merged_task_ids.iter().cloned().collect();
    Ok(())
}

fn build_task_selector_config(
    repo_root: &Path,
    registry: &serde_json::Value,
    canonical: &crate::config::CanonicalConfig,
    env_cfg: &CoordinatorEnvConfig,
    cfg: &CoordinatorConfigResolved,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    state: &CoordinatorRunState,
) -> crate::coordinator::task_selector::TaskSelectorConfig {
    let reference_branch = env_cfg.delivery_branch(coordinator).to_owned();
    let external_merged_ids = registry["external_merged_task_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    crate::coordinator::task_selector::TaskSelectorConfig {
        quota_keys: crate::coordinator::quota_scope::keys(
            repo_root,
            registry,
            canonical,
            &state.normalizer_registry,
        )
        .into(),
        enabled_tools: canonical.tools.enabled.clone(),
        tool_priority: env_cfg
            .tool_priority
            .clone()
            .map(|csv| {
                csv.split(',')
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| cfg.tool_priority.clone()),
        max_parallel_per_tool: env_cfg
            .max_parallel_per_tool_json
            .clone()
            .and_then(|raw| serde_json::from_str::<HashMap<String, usize>>(&raw).ok())
            .unwrap_or_else(|| cfg.max_parallel_per_tool.clone().into_iter().collect()),
        tool_specializations: env_cfg
            .tool_specializations_json
            .clone()
            .and_then(|raw| serde_json::from_str::<HashMap<String, Vec<String>>>(&raw).ok())
            .unwrap_or_else(|| cfg.tool_specializations.clone().into_iter().collect()),
        max_parallel: state.effective_max_parallel,
        default_tool: canonical.tools.enabled.first().cloned().unwrap_or_default(),
        default_base_branch: reference_branch,
        now: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        throttle_registry: state.throttle_registry.clone(),
        rate_limit_fallback_enabled: resolve_rate_limit_fallback_enabled(env_cfg, coordinator),
        external_merged_ids,
        // Reuse the phase attempt budget: a task parked with committed work gets
        // the same number of tries as any other phase before it stops being
        // re-dispatched.
        max_same_worktree_retries: cfg.phase_runner_max_attempts.max(1),
    }
}

#[path = "stall_diagnostics.rs"]
mod stall_diagnostics;
pub use stall_diagnostics::diagnose_stall_native;

/// A cooldown is a planned wait only if removing it would make a task dispatchable.
pub fn waiting_for_tools_native(
    repo_root: &Path,
    canonical: &crate::config::CanonicalConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    state: &CoordinatorRunState,
) -> bool {
    let cfg = CoordinatorConfigResolved::resolve(coordinator);
    let Ok(registry) =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())
    else {
        return false;
    };
    let mut selector = build_task_selector_config(
        repo_root,
        &registry,
        canonical,
        env_cfg,
        &cfg,
        coordinator,
        state,
    );
    let Ok(mut registry) = crate::coordinator::model::TaskRegistry::from_value(&registry) else {
        return false;
    };
    let _ = refresh_selection(repo_root, &mut selector, &mut registry);
    if selector.throttle_registry.is_empty() || !selector.rate_limit_fallback_enabled {
        return false;
    }
    if crate::coordinator::task_selector::select_next_ready_task_typed(&registry, &selector)
        .is_some()
    {
        return false;
    }
    selector.throttle_registry.clear();
    crate::coordinator::task_selector::select_next_ready_task_typed(&registry, &selector).is_some()
}

pub(super) fn select_dispatch_candidate(
    registry: &serde_json::Value,
    config: &crate::coordinator::task_selector::TaskSelectorConfig,
) -> Option<DispatchCandidate> {
    let task = crate::coordinator::task_selector::select_next_ready_task(registry, config)?;
    Some(DispatchCandidate {
        task,
        worktree_slot: WorktreeSlot::Auto,
    })
}

/// Re-acquire the worktree a parked task already holds, preserving its commits.
///
/// Returns `Ok(None)` when the worktree or expected branch is unavailable.
/// The caller must not reset another slot or silently restart the task.
fn resume_attached_worktree(
    repo_root: &Path,
    task_id: &str,
    tool: &str,
    resume: &crate::coordinator::task_selector::ResumeWorktree,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<Option<AcquiredWorktree>> {
    let path = PathBuf::from(&resume.path);
    if !path.join(".git").exists() {
        return Ok(None);
    }
    let _roles = crate::coordinator::worktree_roles::lock(repo_root)?;
    if crate::coordinator::worktree_roles::reserved(&path) {
        return Err(crate::coordinator::worktree_roles::conflict(format!("Task {task_id} retains reserved path {}; recover its worktree ownership before resuming", path.display())));
    }
    let canonical = path.canonicalize().map_err(|source| MaccError::Io {
        path: path.display().to_string(),
        action: "resolve retained checkout".into(),
        source,
    })?;
    if canonical
        == repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_owned())
        || !crate::git::worktrees_for_branch(repo_root, &resume.branch)?
            .iter()
            .any(|registered| {
                registered
                    .canonicalize()
                    .is_ok_and(|other| other == canonical)
            })
        || !ensure_expected_worktree_branch(&path, &resume.branch).unwrap_or(false)
    {
        return Ok(None);
    }
    if !coordinator_engine::is_worktree_healthy(&path) {
        return Err(MaccError::Coordinator {
            code: "resume_worktree_unavailable",
            message: format!("Task {task_id} retains {} but Git has a lock or unfinished operation; existing work was preserved", path.display()),
        });
    }
    let last_commit = crate::git::head_commit(&path)?;
    let active_session_id =
        read_session_id_from_state(repo_root, tool, &path, task_id, "performer");

    let msg = format!(
        "resume_same_worktree task={} path={} branch={} head={}",
        task_id,
        path.display(),
        resume.branch,
        last_commit
    );
    let _ = append_coordinator_event_with_severity(
        repo_root,
        EventKind::WorktreeResumed,
        task_id,
        "dev",
        "info",
        &msg,
        "info",
    );
    if let Some(log) = logger {
        let _ = log.note(format!("- Lifecycle task={} stage=resume {}", task_id, msg));
    }

    Ok(Some(AcquiredWorktree {
        path,
        branch: resume.branch.clone(),
        last_commit,
        active_session_id,
    }))
}

pub(super) async fn acquire_worktree_for_dispatch(
    repo_root: &Path,
    registry: &serde_json::Value,
    candidate: &DispatchCandidate,
    cfg: &CoordinatorConfigResolved,
    state: &mut CoordinatorRunState,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<AcquiredWorktree> {
    let task = &candidate.task;
    let session_cache_ttl_seconds = cfg.session_cache_ttl_seconds;

    // Same-worktree retry: resume in the worktree the task already holds,
    // deliberately *without* sanitizing it. The commits the tool made before
    // reporting `error_with_changes` live on that branch, and resetting to base
    // would strand them.
    if let Some(resume) = &task.resume_worktree {
        return resume_attached_worktree(repo_root, &task.id, &task.tool, resume, logger)?
            .ok_or_else(|| MaccError::Coordinator {
                code: "resume_worktree_unavailable",
                message: format!(
                    "Task {} must resume in {} on branch {}; the worktree or branch is unavailable. Existing work was preserved; refusing a fresh slot.",
                    task.id, resume.path, resume.branch
                ),
            });
    }

    crate::coordinator::scoped_prd::check_base(repo_root, &task.base_branch, &task.id)?;
    let search = find_reusable_worktree_for_task(
        repo_root,
        registry,
        &task.tool,
        &task.base_branch,
        session_cache_ttl_seconds,
        &state.last_session_activity_at,
        &task.id,
    );
    let (reusable, reuse_prepare_error, preserved_prd) = match search {
        Ok((worker, reason)) => (worker, reason, None),
        Err(MaccError::ScopedPrd(incident)) => (None, None, Some(incident)),
        Err(error) => return Err(error),
    };
    if let Some((path, branch, last_commit, skipped_reset, dirty_before)) = reusable {
        let _ = candidate.worktree_slot.clone();
        let warm_by_session = matches!(
            score_worktree_session_warmth(repo_root, &path, &task.tool, session_cache_ttl_seconds),
            crate::coordinator::helpers::SessionWarmth::Warm(_)
        );
        let warm_by_activity = is_worktree_activity_recent(
            &state.last_session_activity_at,
            &path,
            session_cache_ttl_seconds,
        );
        if warm_by_session || warm_by_activity {
            let warm_msg = format!(
                "warm_slot_reuse task={} tool={} path={} warm_session={} warm_recent_activity={}",
                task.id,
                task.tool,
                path.display(),
                warm_by_session,
                warm_by_activity
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::WarmSlotReuse,
                &task.id,
                "dev",
                "info",
                &warm_msg,
                "info",
            );
        }
        let _ = append_coordinator_event_with_severity(
            repo_root,
            EventKind::SanitizeDone,
            &task.id,
            "dev",
            "success",
            &format!(
                "sanitize done task={} mode=reused path={} dirty_before={} skipped_reset={}",
                task.id,
                path.display(),
                dirty_before,
                skipped_reset
            ),
            "info",
        );
        if let Some(log) = logger {
            let _ = log.note(format!(
                "- Lifecycle task={} stage=sanitize path={} dirty_before={} skipped_reset={}",
                task.id,
                path.display(),
                dirty_before,
                skipped_reset
            ));
        }
        let active_session_id =
            read_session_id_from_state(repo_root, &task.tool, &path, &task.id, "performer");
        return Ok(AcquiredWorktree {
            path,
            branch,
            last_commit,
            active_session_id,
        });
    }

    if let Some((reason, detail)) = reuse_prepare_error {
        let _ = append_coordinator_event_with_severity(
            repo_root,
            EventKind::WorktreeRetained,
            &task.id,
            "dispatch",
            "info",
            &format!("Allocating another worker: {reason}: {detail}"),
            "info",
        );
    }
    let _roles = crate::coordinator::worktree_roles::lock(repo_root)?;
    let create_spec = crate::WorktreeCreateSpec {
        slug: crate::coordinator::helpers::next_free_worker_slug(repo_root, &task.tool)?,
        tool: task.tool.clone(),
        count: 1,
        base: task.base_branch.clone(),
        dir: std::path::PathBuf::from(".macc/worktree"),
        scope: None,
        feature: None,
    };
    let mut created = crate::create_worktrees(repo_root, &create_spec).map_err(|error| {
        if let Some(mut incident) = preserved_prd {
            incident.allocation_error = Some(error.to_string());
            MaccError::ScopedPrd(incident)
        } else {
            error
        }
    })?;
    let created = created
        .pop()
        .ok_or_else(|| MaccError::Validation("No worktree created".into()))?;
    if let Some(failed_step) = sanitize_worktree_to_base(&created.path, &task.base_branch).await? {
        let _ = maybe_rollback_new_worktree_on_sanitize_failure(
            repo_root,
            state,
            &task.id,
            failed_step,
            RollbackWorktreeOptions {
                path: Some(&created.path),
                was_newly_created: true,
                enabled: cfg.remove_worktree_on_sanitize_failure,
            },
            logger,
        );
        return Err(MaccError::Coordinator {
            code: "sanitize_new_worktree_failed",
            message: format!("sanitize failed at step '{}'", failed_step),
        });
    }
    if !crate::git::checkout_async(&created.path, &created.branch, false).await? {
        return Err(MaccError::Coordinator {
            code: "restore_task_branch_failed",
            message: created.branch.clone(),
        });
    }
    let last_commit = crate::git::head_commit_async(&created.path)
        .await
        .unwrap_or_default();
    let active_session_id =
        read_session_id_from_state(repo_root, &task.tool, &created.path, &task.id, "performer");
    Ok(AcquiredWorktree {
        path: created.path,
        branch: created.branch,
        last_commit,
        active_session_id,
    })
}

pub(super) fn claim_task_in_registry(
    repo_root: &Path,
    candidate: &DispatchCandidate,
    worktree: &AcquiredWorktree,
    registry: &mut serde_json::Value,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<DispatchClaim> {
    let dispatch_now = now_iso_coordinator();
    // An opaque claim must also be a bounded, filename-safe decision attempt.
    let session_id = format!("coordinator-{}", uuid::Uuid::new_v4());
    let run_id = std::env::var("COORDINATOR_RUN_ID").unwrap_or_else(|_| "-".to_string());
    let coordinator_epoch = std::env::var("COORDINATOR_EPOCH")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let claim_update = coordinator_engine::DispatchClaimUpdate {
        task_id: candidate.task.id.clone(),
        tool: candidate.task.tool.clone(),
        worktree_path: worktree.path.to_string_lossy().to_string(),
        branch: worktree.branch.clone(),
        base_branch: candidate.task.base_branch.clone(),
        last_commit: worktree.last_commit.clone(),
        session_id: session_id.clone(),
        active_session_id: worktree.active_session_id.clone(),
        pid: None,
        phase: "dev".to_string(),
        now: dispatch_now,
        run_id,
        coordinator_epoch,
    };
    coordinator_engine::apply_dispatch_claim_in_registry(registry, &claim_update)?;
    recompute_resource_locks_from_tasks(registry);
    set_registry_updated_at(registry);
    crate::coordinator::state::coordinator_state_registry_save(
        repo_root,
        &BTreeMap::new(),
        registry,
    )?;
    if let Some(log) = logger {
        let _ = log.note(format!(
            "- Lifecycle task={} stage=claim persisted session_id={}",
            candidate.task.id, session_id
        ));
    }
    Ok(DispatchClaim {
        task_id: candidate.task.id.clone(),
        worktree_path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        tool: candidate.task.tool.clone(),
        base_branch: candidate.task.base_branch.clone(),
        active_session_id: worktree.active_session_id.clone(),
        claim_id: session_id,
        resume_attempt: if candidate.task.resume_worktree.is_some() {
            retry_count_for_task(registry, &candidate.task.id).max(1)
        } else {
            0
        },
    })
}

pub(super) fn dispatch_limit_reached(
    repo_root: &Path,
    state: &mut CoordinatorRunState,
    max_dispatch_total: usize,
    logger: Option<&dyn CoordinatorLog>,
) -> bool {
    if max_dispatch_total == 0 || state.dispatched_total_run < max_dispatch_total {
        return false;
    }
    if !state.dispatch_limit_event_emitted {
        let msg = format!(
            "dispatch limit reached run_total={} max_dispatch={}",
            state.dispatched_total_run, max_dispatch_total
        );
        let _ = append_coordinator_event_with_severity(
            repo_root,
            EventKind::DispatchLimitReached,
            "-",
            "dev",
            "done",
            &msg,
            "info",
        );
        if let Some(log) = logger {
            let _ = log.note(format!("- {}", msg));
        }
        state.dispatch_limit_event_emitted = true;
    }
    true
}

async fn verify_performer(
    root: &Path,
    canonical: &crate::config::CanonicalConfig,
    task: &crate::coordinator::model::Task,
    tool: &str,
) -> Result<()> {
    use crate::{
        service::{context::ToolRun, preparation::runtime},
        tool::ToolSpecLoader,
    };
    let (specs, _) =
        ToolSpecLoader::new(ToolSpecLoader::default_search_paths(root)).load_all_with_embedded();
    // Readiness is an optional adapter capability. Leave runners without a
    // probe to the existing checkout and launch validation.
    let Some(spec) = specs.into_iter().find(|s| s.id == tool) else {
        return Ok(());
    };
    let Some(performer) = spec.performer.as_ref().filter(|p| p.preparation.is_some()) else {
        return Ok(());
    };
    let routing = crate::coordinator::model_routing::decide(
        task,
        "implementation",
        canonical.automation.model_routing.as_ref(),
    );
    let tier = (routing.mode == "auto").then(|| routing.tier.as_str());
    let run = ToolRun::resolve_with_tier(&spec, canonical, None, tier);
    let paths = crate::ProjectPaths::from_root(root);
    let performer = performer.clone();
    tokio::task::spawn_blocking(move || runtime::verify(&paths, &spec.id, &performer, &run.model))
        .await
        .map_err(|e| MaccError::Validation(format!("Readiness check interrupted: {e}")))??;
    Ok(())
}

pub(super) async fn run_dispatch_pipeline(
    ctx: DispatchPipelineContext<'_>,
    remaining_budget: usize,
) -> Result<usize> {
    let DispatchPipelineContext {
        repo_root,
        canonical,
        coordinator,
        env_cfg,
        prd_file,
        state,
        logger,
        cfg,
    } = ctx;
    let mut dispatched = 0usize;
    let mut deferred: BTreeMap<String, MaccError> = BTreeMap::new();
    'dispatch: while dispatched < remaining_budget {
        if state.effective_max_parallel > 0
            && state.active_jobs.len() >= state.effective_max_parallel
        {
            break;
        }
        let mut registry = crate::coordinator::state::coordinator_state_registry_load(
            repo_root,
            &BTreeMap::new(),
        )?;
        let mut config = build_task_selector_config(
            repo_root,
            &registry,
            canonical,
            env_cfg,
            cfg,
            coordinator,
            state,
        );
        let mut selection = crate::coordinator::model::TaskRegistry::from_value(&registry)?;
        refresh_selection(repo_root, &mut config, &mut selection)?;
        let mut selection_registry =
            crate::coordinator::drain::selection_registry(repo_root, &selection.to_value()?)?;
        if let Some(tasks) = selection_registry["tasks"].as_array_mut() {
            for t in tasks {
                if t["id"].as_str().is_some_and(|id| deferred.contains_key(id)) {
                    t["state"] = "blocked".into();
                }
            }
        }
        let Some(mut candidate) = select_dispatch_candidate(&selection_registry, &config) else {
            let other_work = !state.active_jobs.is_empty()
                || registry["tasks"].as_array().is_some_and(|tasks| {
                    tasks.iter().any(|t| {
                        t["state"]
                            .as_str()
                            .is_some_and(crate::coordinator::drain::is_pending)
                    })
                });
            if !other_work {
                while let Some((id, error)) = deferred.pop_first() {
                    if super::resource_wait::defer(state, logger, &id, &error) {
                        continue;
                    }
                    if let MaccError::ScopedPrd(incident) = error {
                        failure::before_claim(repo_root, &mut registry, &id, *incident)?;
                        continue 'dispatch;
                    }
                    return Err(error);
                }
            }
            break;
        };
        if !super::decision_preflight::ready(repo_root, &mut registry, &candidate.task.id)? {
            continue;
        }
        let mut typed = crate::coordinator::model::TaskRegistry::from_value(&registry)?;
        let selected = typed
            .find_task(&candidate.task.id)
            .ok_or_else(|| MaccError::Validation("Selected task disappeared".into()))?;
        if let Err(error) =
            crate::coordinator::worker_activity::ensure_available(repo_root, &typed, selected)
        {
            deferred.insert(selected.id.clone(), error);
            continue;
        }
        match crate::session_store::checkpoints::recovery::retry_worker(
            repo_root,
            &typed,
            selected,
            &candidate.task.base_branch,
        ) {
            Ok(Some(binding)) => {
                if !selected.is_awaiting_tool_availability_retry()
                    && selected.task_runtime.retries_count() > config.max_same_worktree_retries
                {
                    super::checkpoint_preflight::block(
                        repo_root,
                        &mut registry,
                        &selected.id,
                        "Retry budget spent for the retained attempt",
                    )?;
                    continue;
                }
                candidate.task.resume_worktree = Some(binding);
            }
            Ok(None) => {}
            Err(error) if crate::prd_queue::reporting::is_resource_wait(&error.to_string()) => {
                deferred.insert(selected.id.clone(), error);
                continue;
            }
            Err(error) => {
                super::checkpoint_preflight::block(
                    repo_root,
                    &mut registry,
                    &selected.id,
                    &error.to_string(),
                )?;
                continue;
            }
        }
        let binding_matches = candidate.task.resume_worktree.as_ref().is_none_or(|r| {
            selected.worktree_path() == Some(r.path.as_str())
                && selected.branch() == Some(r.branch.as_str())
        });
        // Merge-gate: for retry tasks, check if the task branch is already
        // cleanly merged — if so, mark merged and skip dispatch.
        if cfg.merge_gate_on_dispatch
            && binding_matches
            && selected.task_runtime.retries_count() > 0
        {
            let attempt_msg = format!(
                "merge-gate check started task={} base={}",
                candidate.task.id, candidate.task.base_branch
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::MergeGateAttempt,
                &candidate.task.id,
                "dev",
                "started",
                &attempt_msg,
                "info",
            );
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", attempt_msg));
            }
            match merge_gate_check(selected, &candidate.task.base_branch, repo_root)? {
                MergeGateResult::Merged => {
                    let now = now_iso_coordinator();
                    mark_task_merged_from_merge_gate(&mut registry, &candidate.task.id, &now)?;
                    crate::coordinator::state::coordinator_state_registry_save(
                        repo_root,
                        &BTreeMap::new(),
                        &registry,
                    )?;
                    let msg = format!(
                        "merge-gate merged task={} base={}; dispatch canceled",
                        candidate.task.id, candidate.task.base_branch
                    );
                    let _ = append_coordinator_event_with_severity(
                        repo_root,
                        EventKind::MergeGateMerged,
                        &candidate.task.id,
                        "merge",
                        "done",
                        &msg,
                        "info",
                    );
                    if let Some(log) = logger {
                        let _ = log.note(format!("- {}", msg));
                    }
                    continue;
                }
                MergeGateResult::Retained => {
                    let validation_checkout = if let Some(resume) = &candidate.task.resume_worktree
                    {
                        resume_attached_worktree(
                            repo_root,
                            &candidate.task.id,
                            &candidate.task.tool,
                            resume,
                            logger,
                        )?
                    } else {
                        None
                    };
                    let resume_validation = match validation_checkout {
                        Some(worker) => {
                            crate::git::status_porcelain(&worker.path)?.is_empty()
                                && !crate::git::commits_between(
                                    repo_root,
                                    &format!("refs/heads/{}", candidate.task.base_branch),
                                    &format!("refs/heads/{}", worker.branch),
                                )?
                                .is_empty()
                        }
                        None => false,
                    };
                    if let Some(task) = typed.find_task_mut(&candidate.task.id) {
                        task.ensure_runtime().retained_review = Some(Default::default());
                        if resume_validation {
                            task.set_workflow_state(crate::coordinator::WorkflowState::InProgress);
                            let runtime = task.ensure_runtime();
                            runtime.set_status(crate::coordinator::RuntimeStatus::PhaseDone);
                            runtime.current_phase = Some("dev".into());
                            runtime.pid = None;
                            task.touch_state_changed(&now_iso_coordinator());
                        }
                    }
                    registry = typed.to_value()?;
                    let msg = format!(
                        "Retained task={} has no accepted delivery on {}; resuming validation",
                        candidate.task.id, candidate.task.base_branch
                    );
                    let _ = append_coordinator_event_with_severity(
                        repo_root,
                        EventKind::MergeGateRetained,
                        &candidate.task.id,
                        "merge",
                        "warning",
                        &msg,
                        "warning",
                    );
                    if let Some(log) = logger {
                        let _ = log.note(format!("- {}", msg));
                    }
                    if resume_validation {
                        recompute_resource_locks_from_tasks(&mut registry);
                        set_registry_updated_at(&mut registry);
                        crate::coordinator::state::coordinator_state_registry_save(
                            repo_root,
                            &BTreeMap::new(),
                            &registry,
                        )?;
                        continue;
                    }
                }
                MergeGateResult::NoBranchProceed => {
                    let msg = format!(
                        "merge-gate found no mergeable retry branch task={}; proceeding with dispatch",
                        candidate.task.id
                    );
                    let _ = append_coordinator_event_with_severity(
                        repo_root,
                        EventKind::MergeGateNoBranch,
                        &candidate.task.id,
                        "merge",
                        "done",
                        &msg,
                        "info",
                    );
                    if let Some(log) = logger {
                        let _ = log.note(format!("- {}", msg));
                    }
                }
            }
        }
        // Check the selected performer before reserving a worker or consuming a retry.
        let task = typed.find_task(&candidate.task.id).ok_or_else(|| {
            MaccError::Validation("Task disappeared before readiness check".into())
        })?;
        if let Err(error) = verify_performer(repo_root, canonical, task, &candidate.task.tool).await
        {
            deferred.insert(candidate.task.id.clone(), error);
            continue;
        }
        let acquired =
            acquire_worktree_for_dispatch(repo_root, &registry, &candidate, cfg, state, logger)
                .await;
        let worktree = match acquired {
            Ok(worktree) => worktree,
            Err(error) => {
                deferred.insert(candidate.task.id.clone(), error);
                continue;
            }
        };
        let (claim, previous) = {
            let _roles = crate::coordinator::worktree_roles::lock(repo_root)?;
            let typed = crate::coordinator::model::TaskRegistry::from_value(&registry)?;
            if let Err(error) = crate::coordinator::scoped_prd::prepare_dispatch(
                repo_root,
                &typed,
                &worktree.path,
                prd_file,
                &candidate.task.id,
            ) {
                deferred.insert(candidate.task.id.clone(), error);
                continue;
            }
            let previous = typed
                .find_task(&candidate.task.id)
                .cloned()
                .ok_or_else(|| {
                    MaccError::Validation("Selected task disappeared before claim".into())
                })?;
            let claim =
                claim_task_in_registry(repo_root, &candidate, &worktree, &mut registry, logger)?;
            (claim, previous)
        };
        match super::checkpoint_preflight::ready(repo_root, &mut registry, &claim.task_id, prd_file)
        {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) if crate::prd_queue::reporting::is_resource_wait(&error.to_string()) => {
                failure::defer_unstarted(repo_root, &claim, &previous)?;
                deferred.insert(previous.id, error);
                continue;
            }
            Err(error) => return Err(failure::record(repo_root, &claim, error, logger)?),
        }
        let group = launch_performer(
            LaunchPerformerContext {
                repo_root,
                prd_file,
                canonical,
                coordinator,
                env_cfg,
                state,
                logger,
            },
            &claim,
        )
        .await?;
        let Some(group) = group else { continue };
        let _ = append_task_lifecycle_event_with_session(
            repo_root,
            EventKind::TaskDispatched,
            &claim.task_id,
            "dev",
            "started",
            &format!(
                "task {} performer {} tool={} worktree={} pid={}",
                claim.task_id,
                if claim.resume_attempt > 0 {
                    "restarted"
                } else {
                    "started"
                },
                claim.tool,
                claim.worktree_path.display(),
                group.leader
            ),
            claim.active_session_id.as_deref(),
        );
        state.active_jobs.insert(
            claim.task_id.clone(),
            CoordinatorJob {
                tool: claim.tool,
                base_branch: claim.base_branch,
                worktree_path: claim.worktree_path,
                attempt: 1,
                started_at: std::time::Instant::now(),
                group: Some(group),
                failure_signaled_at: None,
            },
        );
        state.dispatch_retry_count.remove(&claim.task_id);
        state.dispatch_retry_not_before.remove(&claim.task_id);
        dispatched += 1;
        state.dispatched_total_run += 1;
        if dispatch_limit_reached(
            repo_root,
            state,
            env_cfg.max_dispatch.unwrap_or(cfg.max_dispatch),
            logger,
        ) {
            break;
        }
    }
    Ok(dispatched)
}

/// Compute model routing env vars for the given task by reading its `routing_hints`
/// from the coordinator state registry.  Always returns a valid decision — falls
/// back to Standard/Standard when routing_hints are absent or malformed.
fn compute_routing_env(
    repo_root: &Path,
    task_id: &str,
    canonical: &crate::config::CanonicalConfig,
) -> Vec<(&'static str, String)> {
    use crate::coordinator::model::Task;
    use crate::coordinator::model_routing::decide;

    // Load the task from the registry to access routing_hints in task.extra.
    // On any read failure, fall back to standard tier with no env injection.
    let task = load_task_for_routing(repo_root, task_id);
    let routing_cfg = canonical.automation.model_routing.as_ref();

    let decision = decide(
        task.as_ref().unwrap_or(&Task::default()),
        "implementation", // conservative default phase for env var injection
        routing_cfg,
    );

    vec![
        ("MACC_MODEL_TIER", decision.tier.as_str().to_string()),
        (
            "MACC_REASONING_DEPTH",
            decision.reasoning_depth.as_str().to_string(),
        ),
        ("MACC_MODEL_ROUTING_MODE", decision.mode.clone()),
    ]
}

fn worktree_apply_error(
    repo_root: &Path,
    claim: &DispatchClaim,
    output: &std::process::Output,
) -> MaccError {
    use std::io::Write;
    let dir = repo_root.join(".macc/log/coordinator");
    let path = dir.join(format!("worktree-apply-{}.log", uuid::Uuid::new_v4()));
    let saved = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        writeln!(
            file,
            "task={} worktree={} status={}",
            claim.task_id,
            claim.worktree_path.display(),
            output.status
        )?;
        file.write_all(b"\n--- stderr ---\n")?;
        file.write_all(&output.stderr)?;
        file.write_all(b"\n--- stdout ---\n")?;
        file.write_all(&output.stdout)?;
        Ok(())
    })();
    let log = match saved {
        Ok(()) => format!("log={}", path.display()),
        Err(error) => format!("could not save diagnostic log: {}", error),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    let mut excerpt: String = detail.chars().take(2048).collect();
    if detail.chars().count() > 2048 {
        excerpt.push_str(" … (see full log)");
    }
    MaccError::Coordinator {
        code: "worktree_apply_failed",
        message: format!(
            "task={} · {} · Apply preparation blocked before performer launch; phase=dev worktree={} status={}; {}{}",
            claim.task_id,
            claim.worktree_path.file_name().unwrap_or_default().to_string_lossy(),
            claim.worktree_path.display(),
            output.status,
            log,
            if excerpt.is_empty() {
                String::new()
            } else {
                format!("\n{}", excerpt)
            },
        ),
    }
}

fn load_task_for_routing(
    repo_root: &Path,
    task_id: &str,
) -> Option<crate::coordinator::model::Task> {
    let registry_value = crate::coordinator::state::coordinator_state_registry_load(
        repo_root,
        &std::collections::BTreeMap::new(),
    )
    .ok()?;
    let typed = crate::coordinator::model::TaskRegistry::from_value(&registry_value).ok()?;
    typed.tasks.into_iter().find(|t| t.id == task_id)
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod handoff_tests;
