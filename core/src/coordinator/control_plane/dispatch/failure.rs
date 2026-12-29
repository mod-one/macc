//! Finalize an owned claim only when no performer has been started.
use super::*;
use crate::coordinator::EventKind;
use crate::coordinator::{model::TaskRegistry, RuntimeStatus, WorkflowState};

/// A lease may appear between selection and checkpoint validation. Restore
/// exactly the pre-claim retry state, including its budget and resume receipt.
pub(super) fn defer_unstarted(
    root: &Path,
    claim: &DispatchClaim,
    previous: &crate::coordinator::model::Task,
) -> Result<()> {
    let value = crate::coordinator::state::coordinator_state_registry_load(root, &BTreeMap::new())?;
    let registry = TaskRegistry::from_value(&value)?;
    let task = registry
        .find_task(&claim.task_id)
        .filter(|task| {
            task.id == previous.id
                && task.task_runtime.claim_id.as_ref() == Some(&claim.claim_id)
                && task.workflow_state() == Some(WorkflowState::Claimed)
                && task.task_runtime.pid.is_none()
        })
        .ok_or_else(|| {
            MaccError::Validation(format!(
                "Cannot defer {} after ownership changed",
                claim.task_id
            ))
        })?;
    crate::coordinator::state::replace_phase_task(
        &crate::ProjectPaths::from_root(root),
        &BTreeMap::new(),
        task,
        previous,
    )
}

pub(super) fn record(
    root: &Path,
    claim: &DispatchClaim,
    cause: MaccError,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<MaccError> {
    let budget_failure = cause
        .to_string()
        .contains(crate::coordinator::decisions::CONTEXT_BUDGET_CODE);
    let drift = cause
        .to_string()
        .contains(crate::session_store::checkpoints::recovery::CODE);
    let code = if budget_failure || drift {
        "E903"
    } else {
        "E901"
    };
    let origin = if drift {
        "checkpoint_preflight"
    } else if budget_failure {
        "decision_context_budget"
    } else {
        "dispatch_preparation"
    };
    let apply_failed = matches!(
        &cause,
        MaccError::Coordinator {
            code: "worktree_apply_failed",
            ..
        }
    );
    let detail = if apply_failed {
        cause.to_string()
    } else {
        format!(
            "task={} phase=dev claim={} worktree={}: {}",
            claim.task_id,
            claim.claim_id,
            claim.worktree_path.display(),
            cause
        )
    };
    let value = crate::coordinator::state::coordinator_state_registry_load(root, &BTreeMap::new())?;
    let mut registry = TaskRegistry::from_value(&value)?;
    let task = registry.find_task_mut(&claim.task_id).ok_or_else(|| {
        MaccError::Validation(format!(
            "Launch preparation failed ({detail}); task disappeared before claim cleanup"
        ))
    })?;
    if task.task_runtime.claim_id.as_deref() != Some(&claim.claim_id)
        || task.workflow_state() != Some(WorkflowState::Claimed)
        || task.task_runtime.pid.is_some()
    {
        return Err(MaccError::Validation(format!("Launch preparation failed ({detail}); ownership changed, so the newer task state was preserved")));
    }
    task.set_workflow_state(WorkflowState::Blocked);
    task.touch_state_changed(&now_iso_coordinator());
    let runtime = task.ensure_runtime();
    runtime.set_status(RuntimeStatus::Failed);
    runtime.clear_last_error_details();
    runtime.last_error = Some(detail.clone());
    runtime.set_last_error_details(code, origin, detail.clone());
    // Retain the branch, full worktree and provider-session identity for recovery.
    runtime.pid = None;
    runtime.completion_kind = if budget_failure || drift {
        Some("precondition_unmet".into())
    } else {
        None
    };
    if budget_failure || drift {
        runtime.unmet_preconditions = vec![detail.clone()];
    }
    if let MaccError::ScopedPrd(incident) = &cause {
        runtime.extra.insert(
            crate::coordinator::scoped_prd::INCIDENT_KEY.into(),
            serde_json::json!(incident),
        );
    }
    runtime.extra.insert(
        "dispatch_preparation_failure".into(),
        serde_json::json!({"claim_id":claim.claim_id,"phase":"dev","stage":if apply_failed {"worktree_apply"} else {"dispatch_preparation"},"cause":cause.to_string()}),
    );
    let mut value = registry.to_value()?;
    recompute_resource_locks_from_tasks(&mut value);
    set_registry_updated_at(&mut value);
    crate::coordinator::state::coordinator_state_registry_save(root, &BTreeMap::new(), &value)
        .map_err(|error| {
            MaccError::Validation(format!(
                "Launch preparation failed ({detail}); could not persist claim cleanup: {error}"
            ))
        })?;
    append_coordinator_event_with_severity(
        root,
        EventKind::DispatchPreparationFailed,
        &claim.task_id,
        "dev",
        "failed",
        &detail,
        "error",
    )?;
    tracing::error!(task_id=%claim.task_id,claim_id=%claim.claim_id,code,cause=%cause,"Performer launch preparation failed; retained task is blocked");
    if let Some(log) = logger {
        log.note(format!("- Dispatch preparation failed: {detail}"))?;
    }
    Ok(MaccError::Coordinator {
        code,
        message: detail,
    })
}

/// Persist the reason a task could not acquire a safe slot. No assignment or
/// performer claim exists for this dispatch attempt.
pub(super) fn before_claim(
    root: &Path,
    value: &mut serde_json::Value,
    id: &str,
    incident: crate::coordinator::scoped_prd::Incident,
) -> Result<()> {
    let mut registry = TaskRegistry::from_value(value)?;
    let task = registry
        .find_task_mut(id)
        .filter(|t| t.state == "todo")
        .ok_or_else(|| {
            MaccError::Validation(format!("Task {id} is no longer ready for dispatch"))
        })?;
    task.set_workflow_state(WorkflowState::Blocked);
    task.touch_state_changed(&now_iso_coordinator());
    let rt = task.ensure_runtime();
    rt.clear_last_error_details();
    rt.last_error = Some(incident.to_string());
    rt.set_last_error_details("E901", "worker_preflight", incident.to_string());
    rt.current_phase = Some("dev".into());
    rt.run_id = std::env::var("COORDINATOR_RUN_ID").ok();
    rt.coordinator_epoch = std::env::var("COORDINATOR_EPOCH")
        .ok()
        .and_then(|e| e.parse().ok());
    rt.set_status(RuntimeStatus::Failed);
    rt.extra.insert(
        crate::coordinator::scoped_prd::INCIDENT_KEY.into(),
        serde_json::json!(incident),
    );
    *value = registry.to_value()?;
    recompute_resource_locks_from_tasks(value);
    set_registry_updated_at(value);
    crate::coordinator::state::coordinator_state_registry_save(root, &BTreeMap::new(), value)?;
    crate::coordinator::scoped_prd::record_event(root, &incident, EventKind::WorkerPreflightBlocked)
}
