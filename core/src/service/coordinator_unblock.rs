//! The same validated unblock/repair operation for offline and owner-loop execution.
use super::*;
use crate::coordinator::control::Request;
use crate::coordinator::EventKind;
#[path = "coordinator_unblock_intent.rs"]
mod intent;
#[path = "coordinator_protocol_recovery.rs"]
mod protocol_recovery;
pub(super) use intent::{parse_args, EVIDENCE_ONLY_FLAG};
pub use intent::{submit_intent, submit_intent_scoped, UnblockOutcome};
pub(super) fn execute(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    task_id: &str,
    evidence: &str,
) -> Result<()> {
    let mut args = BTreeMap::new();
    apply_storage_mode_args(&mut args, env_cfg, coordinator_cfg);
    let value = crate::coordinator::state::coordinator_state_registry_load(&paths.root, &args)?;
    let registry = crate::coordinator::model::TaskRegistry::from_value(&value)?;
    let task = registry.find_task(task_id).ok_or_else(|| {
        MaccError::Validation(format!("Cannot unblock unknown task '{task_id}'."))
    })?;
    task.require_released()?;
    let request = Request::new(task, evidence)?;
    submit(paths, coordinator_cfg, env_cfg, &request)
}

fn coordinator_live(paths: &ProjectPaths) -> bool {
    std::fs::read_to_string(paths.root.join(".macc/state/coordinator.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .is_some_and(crate::coordinator::helpers::is_pid_running)
}

pub fn submit(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    request: &Request,
) -> Result<()> {
    if coordinator_live(paths) {
        crate::coordinator::control::send_sync(&paths.root, request)
    } else {
        let _guard = crate::fs_lock::AdvisoryLock::acquire(
            &paths.macc_dir.join("state/unblock.lock"),
            Duration::ZERO,
            "offline task unblock",
        )?;
        apply(paths, coordinator_cfg, env_cfg, request)
    }
}
pub(crate) fn apply(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    request: &Request,
) -> Result<()> {
    apply_inner(paths, coordinator_cfg, env_cfg, request, None)
}

/// Only an in-process, validated, changed worker candidate can use this path.
/// No flag in a serialized unblock request can bypass the stale retry guard.
pub fn resume_worker_patch(
    paths: &ProjectPaths,
    config: Option<&CoordinatorConfig>,
    task: &crate::coordinator::model::Task,
    patch: &crate::coordinator::repair_handoff::Overlay,
) -> Result<()> {
    let _guard = crate::fs_lock::AdvisoryLock::acquire(
        &paths.macc_dir.join("state/unblock.lock"),
        Duration::ZERO,
        "offline worker patch",
    )?;
    if coordinator_live(paths) {
        return Err(MaccError::Validation(
            "Coordinator already active; worker handoff deferred".into(),
        ));
    }
    let mut request = Request::new(
        task,
        &format!(
            "Supervisor integrated worker tree {} for native validation; no acceptance inferred",
            patch.tree()
        ),
    )?;
    request.restart_only = true;
    apply_inner(
        paths,
        config,
        &CoordinatorEnvConfig::default(),
        &request,
        Some(patch),
    )
}

fn apply_inner(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    request: &Request,
    patch: Option<&crate::coordinator::repair_handoff::Overlay>,
) -> Result<()> {
    request.validate()?;
    let task_id = request.task_id.as_str();
    let evidence = request.evidence.as_str();
    let mut state_args = BTreeMap::new();
    apply_storage_mode_args(&mut state_args, env_cfg, coordinator_cfg);
    let value =
        crate::coordinator::state::coordinator_state_registry_load(&paths.root, &state_args)?;
    let mut registry = crate::coordinator::model::TaskRegistry::from_value(&value)?;
    let occupied: Vec<String> = registry
        .tasks
        .iter()
        .filter(|t| t.id != task_id)
        .filter_map(|t| t.worktree_path().map(str::to_string))
        .collect();
    let task = registry.find_task(task_id).ok_or_else(|| {
        MaccError::Validation(format!("Cannot unblock unknown task '{task_id}'."))
    })?;
    task.require_released()?;
    let prior = task.task_runtime.extra.get("unblock_control");
    if let Some(receipt) = prior.filter(|r| r["request_id"] == request.request_id) {
        if receipt["request_hash"] != request.digest()? {
            return Err(MaccError::Validation(
                "Unblock request ID was reused with different content".into(),
            ));
        }
        return Ok(());
    }
    let revision = crate::coordinator::control::task_revision(task)?;
    // A client may retry with a new UUID, with or without refreshing the registry.
    // Only the same proof on the still-queued result is a no-op.
    if prior.is_some_and(|r| {
        (r["expected_revision"] == request.expected_revision
            || revision == request.expected_revision)
            && r["evidence"] == evidence
            && r["restart_only"] == request.restart_only
            && r["next_state"] == task.state
            && task.workflow_state() != Some(WorkflowState::Blocked)
            && task.task_runtime.pid.is_none()
            && task.task_runtime.last_error_code.is_none()
    }) {
        return Ok(());
    }
    if revision != request.expected_revision {
        return Err(MaccError::Validation(
            "Unblock task revision changed; reload and review the blocked task".into(),
        ));
    }
    if task.workflow_state() != Some(WorkflowState::Blocked) {
        return Err(MaccError::Validation(format!(
            "Task '{task_id}' is not blocked."
        )));
    }
    if task.task_runtime.last_error_code.as_deref() == Some("E905") {
        return Err(MaccError::Validation(format!(
            "Task '{task_id}' is blocked by a dependency. Resolve or unblock the root task shown in its error instead."
        )));
    }
    if task.current_phase() == "fix"
        && task.task_runtime.last_error_origin.as_deref() == Some("review_budget")
    {
        let limit = env_cfg
            .max_review_cycles
            .or_else(|| coordinator_cfg.and_then(|c| c.max_review_cycles));
        crate::coordinator::review_budget::ensure_resume_available(task, limit)?;
    }
    if patch.is_some() {
        if task.task_runtime.last_error_code.as_deref() != Some("E902")
            || task.task_runtime.completion_kind.as_deref() != Some("error_with_changes")
            || task.current_phase() != "dev"
            || !crate::supervisor::incident::repair_candidate(task)
            || !task.has_worktree_attached()
            || !task.task_runtime.resume_checks.is_empty()
            || task
                .worktree_path()
                .is_some_and(|p| occupied.iter().any(|other| other == p))
            || crate::coordinator::decisions::pending_for_task(&paths.root, task_id)?.is_some()
        {
            return Err(MaccError::Validation(
                "Worker is not eligible for a supervisor patch".into(),
            ));
        }
    } else if task.task_runtime.last_error_code.as_deref() == Some("E902") {
        let limit = env_cfg
            .phase_runner_max_attempts
            .unwrap_or_else(|| {
                crate::config::CoordinatorConfigResolved::resolve(coordinator_cfg)
                    .phase_runner_max_attempts
            })
            .max(1);
        if task.task_runtime.retries_count() >= limit {
            crate::session_store::checkpoints::recovery::guard_fresh_retry(task)?;
        }
    }
    crate::coordinator::decisions::check_unblock_owner(&paths.root, task)?;
    let merge_checkpoint =
        crate::session_store::checkpoints::recovery::merge_checkpoint_failure(&paths.root, task);
    if merge_checkpoint {
        crate::session_store::checkpoints::worker_merge::retain(&paths.root, &registry, task)?;
    }
    let scoped_recovery = crate::coordinator::scoped_prd::is_dispatch_failure(task);
    let release_worker = if scoped_recovery {
        let prd =
            crate::prd_queue::active_path(&paths.root, coordinator_cfg, env_cfg.prd.as_deref())?;
        let reference =
            crate::config::CoordinatorConfigResolved::resolve(coordinator_cfg).reference_branch;
        crate::coordinator::scoped_prd::recover_dispatch(
            &paths.root,
            &registry,
            task,
            &prd,
            &reference,
        )?
    } else {
        false
    };
    let task = registry
        .find_task_mut(task_id)
        .expect("validated task remains in registry");
    if release_worker {
        task.clear_assignment();
    }
    let restored = protocol_recovery::restore(paths, coordinator_cfg, task, &occupied)?;
    if restored.is_some() {
        // Persist only the blocked ownership binding before checkpoint validation.
        // A later rejection leaves the task blocked and protects this worker.
        crate::coordinator::state::coordinator_state_registry_save(
            &paths.root,
            &state_args,
            &registry.to_value()?,
        )?;
    }
    drop(restored);
    let task = registry.find_task_mut(task_id).unwrap();
    crate::coordinator::worktree_recovery::recover_task(&paths.root, task)?;
    // A successful unblock must not immediately redispatch a stale checkpoint.
    crate::session_store::checkpoints::recovery::ensure_task_ready(&paths.root, task_id)?;
    // Reconcile before changing task state. A conflict preserves the original
    // worktree and leaves the task blocked, with durable content/index refs.
    let repaired_base = if task.has_worktree_attached() {
        let reference =
            crate::config::CoordinatorConfigResolved::resolve(coordinator_cfg).reference_branch;
        if let Some(patch) = patch {
            Some(patch.apply(&paths.root, task, &reference)?)
        } else if merge_checkpoint {
            let base = crate::coordinator::retained_reconciliation::reconcile(
                &paths.root,
                task,
                &reference,
                None,
                true,
            );
            if base.is_none() && !crate::coordinator::conflict_repair::repairing(task) {
                return Err(MaccError::Validation(
                    task.task_runtime
                        .last_error_message
                        .clone()
                        .unwrap_or_else(|| "Retained integration requires reconciliation".into()),
                ));
            }
            base
        } else {
            Some(crate::coordinator::repair_handoff::reconcile_task(
                &paths.root,
                task,
                &reference,
            )?)
        }
    } else {
        None
    };
    let mut receipt = reconcile_receipt(paths, &state_args, &registry, request)?;
    let task = registry.find_task_mut(task_id).unwrap();
    if let Some(block) = task.blocked_on_external.as_ref() {
        task.task_runtime.external_block_resolution =
            Some(crate::coordinator::model::ExternalBlockResolution {
                block_digest: None,
                evidence: evidence.to_string(),
                resolved_at: crate::coordinator::helpers::now_iso_coordinator(),
                block_reason: block.reason.clone(),
                tracking_id: block.tracking_id.clone(),
            });
    }
    let next_state = if merge_checkpoint
        || matches!(
            task.task_runtime.last_error_origin.as_deref(),
            Some("worktree_ownership" | "review_budget")
        )
        || task.task_runtime.last_error_code.as_deref() == Some("DM_CONTEXT")
        || crate::coordinator::phase_diagnostics::retained_phase_precondition(task)
    {
        crate::coordinator::retained_reconciliation::resume_state(&paths.root, task)
    } else if crate::coordinator::phase_diagnostics::retained_review_protocol(task) {
        WorkflowState::Reviewing
    } else if task.task_runtime.last_error_code.as_deref() == Some("E103")
        && task.has_worktree_attached()
    {
        crate::coordinator::retained_reconciliation::resume_state(&paths.root, task)
    } else {
        WorkflowState::Todo
    };
    task.set_workflow_state(next_state);
    receipt["next_state"] = task.state.clone().into();
    let repaired_worker_attached = task.has_worktree_attached();
    let runtime = task.ensure_runtime();
    runtime.set_status(RuntimeStatus::Idle);
    runtime.pid = None;
    if let Some(base) = repaired_base {
        runtime.extra.insert(
            crate::coordinator::repair_handoff::RESUME_KEY.into(),
            serde_json::json!({"base":base,"evidence":evidence}),
        );
    }
    if scoped_recovery {
        runtime.extra.insert(crate::coordinator::scoped_prd::RECOVERY_KEY.into(),serde_json::json!({
            "claim_id":runtime.claim_id,"run_id":runtime.run_id,"epoch":runtime.coordinator_epoch,"worktree_retained":repaired_worker_attached
        }));
    }
    runtime.last_error = None;
    runtime.clear_last_error_details();
    runtime
        .extra
        .remove(crate::coordinator::precondition_scope::OUT_OF_SCOPE_FIX_KEY);
    runtime.extra.remove("pending_unblock_control");
    runtime.extra.insert("unblock_control".into(), receipt);
    let changed = crate::coordinator::task_selector::reconcile_task_blocks(
        &mut registry,
        &crate::coordinator::helpers::now_iso_coordinator(),
    );
    crate::coordinator::state::coordinator_state_registry_save(
        &paths.root,
        &state_args,
        &registry.to_value()?,
    )?;
    let detail = format!(
        "Task {task_id} unblocked with evidence: {evidence}. Reconciled: {}",
        if changed.is_empty() {
            "none".to_string()
        } else {
            changed.join(", ")
        }
    );
    crate::coordinator::helpers::append_coordinator_event_with_severity(
        &paths.root,
        EventKind::TaskUnblocked,
        task_id,
        "dispatch",
        next_state.as_str(),
        &detail,
        "info",
    )?;
    tracing::info!(task_id,request_id=%request.request_id,"Unblock command applied by registry owner");
    Ok(())
}

fn reconcile_receipt(
    paths: &ProjectPaths,
    state_args: &BTreeMap<String, String>,
    registry: &crate::coordinator::model::TaskRegistry,
    request: &Request,
) -> Result<serde_json::Value> {
    let task_id = request.task_id.as_str();
    let task = registry.find_task(task_id).expect("validated task");
    // Keep ownership and the block until the final decision context has
    // actually been reconciled. The staged receipt never acknowledges success.
    let mut receipt = serde_json::json!({
        "request_id":request.request_id, "request_hash":request.digest()?,
        "expected_revision":request.expected_revision, "evidence":request.evidence,
        "restart_only":request.restart_only,
        "applied_at":crate::coordinator::helpers::now_iso_coordinator(),
    });
    if request.restart_only {
        receipt["actor"] = "macc".into();
        receipt["retained_operator_evidence"] = task
            .task_runtime
            .extra
            .get("unblock_control")
            .and_then(crate::coordinator::decisions::operator_evidence)
            .unwrap_or_default();
    } else {
        receipt["actor"] = operator_identity(&paths.root).into();
    }
    if crate::session_store::checkpoints::recovery::has_task_checkpoint(&paths.root, task_id)? {
        let prior = registry.to_value()?;
        let mut staged = registry.clone();
        staged
            .find_task_mut(task_id)
            .unwrap()
            .task_runtime
            .extra
            .insert("pending_unblock_control".into(), receipt.clone());
        crate::coordinator::state::coordinator_state_registry_save(
            &paths.root,
            state_args,
            &staged.to_value()?,
        )?;
        if let Err(error) =
            crate::session_store::checkpoints::recovery::ensure_task_ready(&paths.root, task_id)
        {
            crate::coordinator::state::coordinator_state_registry_save(
                &paths.root,
                state_args,
                &prior,
            )?;
            return Err(error);
        }
    }
    Ok(receipt)
}
